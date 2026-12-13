import fcntl
import hashlib
import json
import os
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from base64 import b64decode
from pathlib import Path


def fill_pipe(writer):
    size = 0
    os.set_blocking(writer, False)
    for chunk in (b"x" * 4096, b"x"):
        try:
            while True:
                size += os.write(writer, chunk)
        except BlockingIOError:
            pass
    os.set_blocking(writer, True)
    return size


def check_cold_restore(cli, base_args, root, app):
    lifetime = 15
    timeout = ["--timeout", f"{lifetime}s"]
    archive = root / "timed-restore.kc"
    captured = cli("--app", app, *timeout, "--save-checkpoint", archive)
    restore = [
        *base_args, *timeout, "--restore-checkpoint", archive,
        "--checkpoint-digest", captured.stdout.decode().strip(),
    ]
    cache = root / "cold-restore-cache"
    cache.mkdir(mode=0o700)
    restore += ["--cache-dir", cache, "--restore-timeout", "120s"]
    with (cache / "component-v2-publication.lock").open("wb") as publication:
        os.fchmod(publication.fileno(), 0o600)
        fcntl.flock(publication, fcntl.LOCK_EX)
        with subprocess.Popen(
            [*restore, "--checkpoint-generation", "0"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as process:
            try:
                deadline = time.monotonic() + 60
                while not any(cache.glob("checkpoint-build-*.lock")):
                    assert process.poll() is None, process.stderr.read()
                    assert time.monotonic() < deadline, "restore never reached image preparation"
                    time.sleep(0.05)
                try:
                    process.wait(timeout=lifetime + 1)
                except subprocess.TimeoutExpired:
                    pass
                else:
                    raise AssertionError(("restore exited during preparation", process.stderr.read()))
                fcntl.flock(publication, fcntl.LOCK_UN)
                stdout, stderr = process.communicate(input=b"cold restore\n", timeout=120)
                assert process.returncode == 0, stderr
                assert stdout == b"resumed: cold restore\n", stdout
            finally:
                if process.poll() is None:
                    process.kill()

    with subprocess.Popen(
        [*restore, "--checkpoint-generation", "1"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as process:
        try:
            process.wait(timeout=lifetime + 30)
            stdout, stderr = process.communicate()
            assert process.returncode == 1 and stdout == b"", (process.returncode, stdout, stderr)
            assert b"guest execution timed out" in stderr, stderr
        finally:
            if process.poll() is None:
                process.kill()


def main(executable, runtime):
    def cli(*args, **options):
        result = subprocess.run(
            [executable, *args], capture_output=True, timeout=120, **options
        )
        assert result.returncode == 0, (result.args, result.stderr)
        return result

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        app = root / "app"
        ebin = app / "lib" / "snapshot_app" / "ebin"
        ebin.mkdir(parents=True)
        priv = ebin.parent / "priv"
        priv.mkdir()
        (app / "app").write_text("snapshot_app\n")
        (app / "sys.config").write_text("[].\n")
        manifest = json.loads((Path(runtime) / "manifest.json").read_text())
        (app / "kettlecorn.json").write_text(json.dumps({
            "elixir": manifest["elixir"],
            "otp": manifest["otp"].split(".")[0],
            "protocol": manifest["protocol"],
        }))
        (ebin / "snapshot_app.app").write_text(
            "{application, snapshot_app, [{vsn, \"1\"}, "
            "{applications, [kernel, stdlib]}, {modules, [snapshot_app]}, "
            "{mod, {snapshot_app, []}}]}.\n"
        )
        beam = cli(
            "-e",
            r'''
            File.write!("/tmp/snapshot_app.erl", ~S"""
            -module(snapshot_app).
            -export([start/2, stop/1]).
            start(_, _) ->
                case application:get_env(snapshot_app, fail_boot, false) of
                    true -> {error, snapshot_boot_failure};
                    false -> start_worker()
                end.
            start_worker() ->
                io:format("booted~n"),
                io:format(standard_error, "snapshot boot diagnostic~n", []),
                Worker = spawn(fun() ->
                    Line = io:get_line(""),
                    io:format("resumed: ~s", [Line]),
                    case unicode:characters_to_binary(Line) of
                        <<"late\n">> ->
                            true = code:add_patha(code:priv_dir(snapshot_app)),
                            ok = checkpoint_late:value(),
                            ok = 'Elixir.Kettlecorn.Preload':flush();
                        <<"eof\n">> ->
                            eof = io:get_line(""),
                            io:put_chars(binary:copy(<<"x">>, 2 * 1024 * 1024));
                        _ -> ok
                    end,
                    erlang:halt()
                end),
                {ok, Worker}.
            stop(_) -> ok.
            """)
            File.write!("/tmp/checkpoint_late.erl", """
            -module(checkpoint_late).
            -export([value/0]).
            value() -> ok.
            """)
            for source <- [~c"/tmp/snapshot_app.erl", ~c"/tmp/checkpoint_late.erl"] do
              {:ok, _, beam} = :compile.file(source, [:binary])
              IO.puts(Base.encode64(beam))
            end
            ''',
        ).stdout
        app_beam, late_beam = beam.splitlines()
        (ebin / "snapshot_app.beam").write_bytes(b64decode(app_beam, validate=True))
        (priv / "checkpoint_late.beam").write_bytes(b64decode(late_beam, validate=True))

        archive = root / "app.kc"
        (app / "sys.config").write_text("[{snapshot_app, [{fail_boot, true}]}].\n")
        failed = subprocess.run(
            [executable, "--app", app, "--save-checkpoint", archive],
            capture_output=True, timeout=120,
        )
        assert failed.returncode != 0 and failed.stdout == b"", failed
        assert b"snapshot_boot_failure" in failed.stderr, failed.stderr
        assert not archive.exists()
        (app / "sys.config").write_text("[].\n")

        memory = ["--max-memory", "134217728"]
        reader, writer = os.pipe()
        try:
            fill_pipe(writer)
            started = time.monotonic()
            captured = subprocess.run(
                [executable, "--app", app, "--preload", "on", "--checkpoint-timeout", "60s", *memory,
                 "--save-checkpoint", archive],
                stdout=subprocess.PIPE, stderr=writer, timeout=120,
            )
            elapsed = time.monotonic() - started
            assert captured.returncode == 0, (captured.returncode, archive.exists(), elapsed)

            blocked_timeout = root / "blocked-timeout.kc"
            with subprocess.Popen(
                [executable, "--app", app, "--checkpoint-timeout", "1ms",
                 "--save-checkpoint", blocked_timeout],
                stdout=subprocess.PIPE, stderr=writer, start_new_session=True,
            ) as process:
                try:
                    stdout, _ = process.communicate(timeout=15)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    raise AssertionError("snapshot timeout hung with a full stderr pipe") from None
                assert process.returncode == 1 and stdout == b""
                assert not blocked_timeout.exists()
        finally:
            os.close(writer)
            os.close(reader)
        blocked_digest = root / "blocked-digest.kc"
        reader, writer = socket.socketpair()
        with reader, writer:
            writer.setblocking(False)
            for chunk in (b"x" * 4096, b"x"):
                try:
                    while True:
                        writer.send(chunk)
                except BlockingIOError:
                    pass
            writer.setblocking(True)
            with subprocess.Popen(
                [executable, "--app", app, "--checkpoint-timeout", "90s", *memory,
                 "--save-checkpoint", blocked_digest],
                stdout=writer, stderr=subprocess.PIPE, start_new_session=True,
            ) as process:
                try:
                    deadline = time.monotonic() + 60
                    while not blocked_digest.exists() and process.poll() is None:
                        assert time.monotonic() < deadline, "checkpoint was never published"
                        time.sleep(0.05)
                    assert blocked_digest.is_file()
                    assert process.poll() is None, "digest bypassed the full socket"
                    process.terminate()
                    _, stderr = process.communicate(timeout=10)
                    assert process.returncode == 143, stderr
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)

        digest = captured.stdout.decode().strip()
        with archive.open("rb") as contents:
            assert digest == hashlib.file_digest(contents, "sha256").hexdigest()
        restore_args = [
            *memory, "--preload", "on",
            "--restore-checkpoint", archive, "--checkpoint-digest", digest,
        ]
        restore = [*restore_args, "--checkpoint-generation", "1"]
        restored = cli(*restore, "--restore-timeout", "90s", input=b"hello\n")
        assert restored.stdout == b"resumed: hello\n", restored.stdout

        for args in (restore, ["-e", "IO.puts(:ok)"]):
            oversized = subprocess.run(
                [executable, "--timeout", "18446744073709551615s", *args],
                capture_output=True, timeout=15,
            )
            assert oversized.returncode == 1, oversized
            assert b"guest lifetime is too large" in oversized.stderr, oversized.stderr

        reader, writer = os.pipe()
        with os.fdopen(reader, "rb") as diagnostic, os.fdopen(writer, "wb") as stderr:
            filled = fill_pipe(stderr.fileno())
            with subprocess.Popen(
                [executable, *restore_args, "--checkpoint-generation", "2"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr,
                start_new_session=True,
            ) as process:
                stderr.close()
                try:
                    process.stdin.write(b"late\n")
                    process.stdin.flush()
                    assert select.select([process.stdout], [], [], 60)[0], "restore produced no output"
                    assert process.stdout.readline() == b"resumed: late\n"
                    try:
                        process.wait(timeout=1)
                    except subprocess.TimeoutExpired:
                        pass
                    else:
                        raise AssertionError(f"restore exited with stderr full: {process.returncode}")
                    assert diagnostic.read(filled) == b"x" * filled
                    process.communicate(timeout=15)
                    assert process.returncode == 0, process.returncode
                    assert b"checkpoint_late was loaded after preload\n" in diagnostic.read()
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)

        with subprocess.Popen(
            [executable, *restore_args, "--checkpoint-generation", "3"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True,
        ) as process:
            try:
                process.stdin.write(b"eof\n")
                process.stdin.close()
                process.stdin = None
                assert select.select([process.stdout], [], [], 60)[0], "restore produced no output"
                try:
                    process.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    pass
                else:
                    raise AssertionError(f"restore exited with stdout full: {process.returncode}")
                stdout, stderr = process.communicate(timeout=30)
                assert process.returncode == 0, stderr
                assert stdout == b"resumed: eof\n" + b"x" * (2 * 1024 * 1024)
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)

        denied = subprocess.run(
            [executable, "--http", *restore], capture_output=True, timeout=15,
        )
        assert denied.returncode != 0 and b"checkpoint runtime or launch settings differ from capture" in denied.stderr

        denied_timeout = subprocess.run(
            [executable, "--checkpoint-timeout", "90s", *restore], capture_output=True, timeout=15,
        )
        assert denied_timeout.returncode != 0
        assert b"--checkpoint-timeout requires --save-checkpoint" in denied_timeout.stderr, denied_timeout.stderr

        expired_restore = subprocess.run(
            [executable, "--restore-timeout", "1ms", *restore_args, "--checkpoint-generation", "4"],
            capture_output=True, timeout=15,
        )
        assert expired_restore.returncode != 0, expired_restore
        assert b"restore command timed out (--restore-timeout)" in expired_restore.stderr, \
            expired_restore.stderr

        unrestored_timeout = subprocess.run(
            [executable, "--restore-timeout", "1s", "-e", "IO.puts(:ok)"],
            capture_output=True, timeout=15,
        )
        assert unrestored_timeout.returncode != 0
        assert b"--restore-checkpoint" in unrestored_timeout.stderr, unrestored_timeout.stderr

        expired = subprocess.run(
            [executable, "--app", app, "--timeout", "90s", "--checkpoint-timeout", "1ms",
             "--save-checkpoint", root / "expired.kc"],
            capture_output=True, timeout=15,
        )
        assert expired.returncode != 0 and b"timed out" in expired.stderr, expired.stderr
        assert expired.stdout == b"" and not (root / "expired.kc").exists()


        launcher = Path(runtime) / "bin" / "kettlecorn-launch"
        guest_root = root / "guest-root"
        base_args = [launcher, "--runtime", runtime, "--root", guest_root]
        subprocess.run([*base_args, "--prepare-root"], timeout=15, check=True)
        check_cold_restore(cli, base_args, root, app)

        unlimited = ["--max-memory", "unlimited"]
        unlimited_archive = root / "unlimited.kc"
        captured = cli("--app", app, *unlimited, "--save-checkpoint", unlimited_archive)
        restore_unlimited = [
            "--restore-checkpoint", unlimited_archive, "--checkpoint-digest",
            captured.stdout.decode().strip(),
        ]
        denied = subprocess.run(
            [executable, *restore_unlimited, "--checkpoint-generation", "0"],
            capture_output=True, timeout=15,
        )
        assert denied.returncode == 1, denied
        assert b"checkpoint runtime or launch settings differ from capture" in denied.stderr, denied.stderr
        restored = cli(*unlimited, *restore_unlimited, "--checkpoint-generation", "1", input=b"hello\n")
        assert restored.stdout == b"resumed: hello\n", restored.stdout

        cache = root / "cold-cache"
        cache.mkdir(mode=0o700)
        cold_archive = root / "cold.kc"
        with (cache / "component-v2-publication.lock").open("wb") as publication:
            # Stop component preparation at publication to distinguish the
            # VM lifetime from the save operation's longer deadline.
            os.fchmod(publication.fileno(), 0o600)
            fcntl.flock(publication, fcntl.LOCK_EX)
            expired = subprocess.run(
                [*base_args, "--cache-dir", cache, "--timeout", "1s",
                 "--checkpoint-timeout", "90s", "--save-checkpoint", cold_archive],
                capture_output=True, timeout=15,
            )
            assert expired.returncode != 0 and b"timed out" in expired.stderr, expired.stderr
            assert expired.stdout == b"" and not cold_archive.exists()

if __name__ == "__main__":
    main(shutil.which(sys.argv[1]), sys.argv[2])
