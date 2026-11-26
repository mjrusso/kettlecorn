import os
import subprocess
import sys
import tempfile
from pathlib import Path


runtime = Path(sys.argv[1])
launcher = runtime / "bin/kettlecorn-launch"

script = """
path = __ENV__.file
original = File.read!(path)
{:error, _} = File.write("/work/new", "new")
{:error, _} = File.write(path, "new", [:append])
{:error, _} = :file.open(String.to_charlist(path), [:raw, :read, :write])
{:error, _} = File.open(path, [:write])
{:error, _} = File.rename(path, "/tmp/renamed")
{:error, _} = File.rm(path)
{:error, _} = File.write("/home/new", "new")
^original = File.read!(path)
:ok = File.write("/tmp/new", "scratch")
"scratch" = File.read!("/tmp/new")
:ok = File.write("/scratch/nested/new", "nested")
IO.puts("scratch_ok")
"""

with tempfile.TemporaryDirectory() as directory:
    work = Path(directory)
    instances = work / "instances"
    instances.mkdir()
    source = work / "input.exs"
    source.write_text(script)
    cli = [str(runtime / "bin/kettlecorn-run"), "--runtime", str(runtime)]
    env = {**os.environ, "TMPDIR": str(instances)}
    result = subprocess.run(
        cli
        + ["--read-only", "--writable-dir", "/tmp", "--writable-dir", "/scratch/nested"]
        + [str(source)],
        text=True, capture_output=True, timeout=30, env=env,
    )
    assert result.returncode == 0, result
    assert result.stdout.strip() == "scratch_ok", result
    assert list(instances.iterdir()) == []
    assert source.read_text() == script

    result = subprocess.run(
        cli + ["--read-only", "-e", '{:error, _} = File.write("/tmp/new", "new")'],
        text=True, capture_output=True, timeout=30, env=env,
    )
    assert result.returncode == 0, result

    for options, error in [
        (["--writable-dir", "/tmp"], "required arguments were not provided"),
        (["--read-only", "--writable-dir", "/work"], "directory must be empty after staging"),
    ]:
        result = subprocess.run(
            cli + options + [str(source)], text=True, capture_output=True, timeout=30, env=env,
        )
        assert result.returncode != 0 and error in result.stderr, result
        assert list(instances.iterdir()) == []

    root = work / "root"
    base = [str(launcher), "--runtime", str(runtime), "--root", str(root)]
    subprocess.run(base + ["--prepare-root"], check=True)
    result = subprocess.run(
        base + ["--read-only", "--print-wasmtime-command"],
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode != 0 and "can't express --read-only" in result.stderr, result
    assert result.stdout == "", result

print("read-only scripts, evaluation, scratch space, and cleanup: ok")
