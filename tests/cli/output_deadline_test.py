from concurrent.futures import ThreadPoolExecutor
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile


runtime = Path(sys.argv[1])
runner = sys.argv[2]
launcher = runtime / "bin/kettlecorn-launch"
output = 'IO.binwrite(:binary.copy("x", 8192))'
# The lifetime includes guest boot, which needs several seconds on busy CI workers.
timeout_seconds = 30


def expect_failure(command, **options):
    reader, writer = os.pipe()
    try:
        if hasattr(fcntl, "F_SETPIPE_SZ"):
            try:
                fcntl.fcntl(writer, fcntl.F_SETPIPE_SZ, 1024 * 1024)
            except OSError:
                pass
        os.set_blocking(writer, False)
        try:
            while True:
                os.write(writer, b"x" * 65536)
        except BlockingIOError:
            pass
        with subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=writer,
            stderr=subprocess.PIPE,
            start_new_session=True,
            **options,
        ) as process:
            try:
                _, stderr = process.communicate(timeout=timeout_seconds + 5)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                raise AssertionError("launcher did not stop with an open, unread stdout pipe")
            assert process.returncode == 1, stderr
            return stderr
    finally:
        os.close(writer)
        os.close(reader)


def prepared_launcher(root):
    base = [str(launcher), "--runtime", str(runtime), "--root", str(root)]
    subprocess.run(base + ["--prepare-root"], check=True)
    return base


def times_out(base, stderr, code):
    expect_failure(
        base + ["--stderr", str(stderr), "--timeout", f"{timeout_seconds}s", "--", "-e", code]
    )
    marker = json.loads(stderr.with_suffix(".stopped").read_text())
    assert marker["outcome"] == "timeout" and "fuel_consumed" not in marker, marker


with tempfile.TemporaryDirectory() as directory:
    directory = Path(directory)
    root = directory / "root"
    running_root = directory / "running-root"
    base = prepared_launcher(root)
    running = prepared_launcher(running_root)
    subprocess.run(
        base + ["--timeout", f"{timeout_seconds}s", "--", "-e", ":ok"],
        check=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
    )
    with ThreadPoolExecutor(max_workers=2) as pool:
        after_exit = pool.submit(
            times_out,
            base,
            directory / "exit",
            output + '; File.write!("/finished", "done"); :erlang.halt(0)',
        )
        while_running = pool.submit(
            times_out,
            running,
            directory / "running",
            output + '; File.write!("/waiting", "ready"); Process.sleep(:infinity)',
        )
        after_exit.result()
        while_running.result()
    assert (root / "finished").read_text() == "done"
    assert (running_root / "waiting").read_text() == "ready"

    instances = directory / "instances"
    instances.mkdir()
    wrapper_stderr = expect_failure(
        [
            runner,
            "--runtime",
            str(runtime),
            "--timeout",
            f"{timeout_seconds}s",
            "-e",
            output + '; IO.puts(:stderr, "wrapper guest ready")',
        ],
        env={**os.environ, "TMPDIR": str(instances)},
    ).splitlines()
    assert b"wrapper guest ready" in wrapper_stderr, wrapper_stderr
    assert b"guest execution timed out" in wrapper_stderr, wrapper_stderr
    assert not list(instances.iterdir()), "CLI left a private root after timeout"

    fuel = ["--fuel", "3000000000"]
    subprocess.run(
        base + fuel + ["--timeout", f"{timeout_seconds}s", "--", "-e", ":ok"],
        check=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
    )
    stderr = directory / "fuel"
    expect_failure(
        base
        + fuel
        + [
            "--stderr",
            str(stderr),
            "--",
            "-e",
            output
            + '; File.write!("/fuel_started", "done"); '
            + "Stream.repeatedly(fn -> 1 end) |> Stream.run()",
        ]
    )
    marker = json.loads(stderr.with_suffix(".stopped").read_text())
    assert marker["outcome"] == "out_of_fuel", marker
    assert marker["fuel_consumed"] == 3_000_000_000, marker
    assert (root / "fuel_started").read_text() == "done"

print("output deadline, fuel exhaustion, termination publication, and CLI cleanup: ok")
