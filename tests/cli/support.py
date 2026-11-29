import os
import subprocess


def prepared_launcher(runtime, root):
    launcher = runtime / "bin/kettlecorn-launch"
    command = [str(launcher), "--runtime", str(runtime), "--root", str(root)]
    subprocess.run(command + ["--prepare-root"], check=True)
    return command


def instance_environment(scratch):
    instances = scratch / "instances"
    instances.mkdir()
    return instances, {**os.environ, "TMPDIR": str(instances)}


def assert_no_instances(directory):
    remaining = list(directory.iterdir())
    assert not remaining, f"CLI left private roots: {remaining}"
