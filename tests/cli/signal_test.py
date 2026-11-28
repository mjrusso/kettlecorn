from contextlib import suppress
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time


runner = sys.argv[1]

with tempfile.TemporaryDirectory() as scratch:
    scratch = Path(scratch)
    instances = scratch / "instances"
    instances.mkdir()
    log_path = scratch / "output"

    for signum in [signal.SIGTERM, signal.SIGINT]:
        with log_path.open("wb") as log:
            wrapper = subprocess.Popen(
                [runner, "-e", 'IO.puts("ready"); Process.sleep(:infinity)'],
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=subprocess.STDOUT,
                env={**os.environ, "TMPDIR": str(instances)},
                start_new_session=True,
            )
        try:
            deadline = time.monotonic() + 60
            while b"ready" not in log_path.read_bytes().splitlines():
                assert wrapper.poll() is None and time.monotonic() < deadline, log_path.read_text()
                time.sleep(0.1)

            # Signal only the wrapper so its forwarding is exercised.
            wrapper.send_signal(signum)
            assert wrapper.wait(timeout=30) == 128 + signum, log_path.read_text()
            assert not list(instances.iterdir()), "CLI left a private root after a signal"
            try:
                os.killpg(wrapper.pid, 0)
            except ProcessLookupError:
                pass
            else:
                raise AssertionError("CLI left processes after handling a signal")
        finally:
            with suppress(ProcessLookupError):
                os.killpg(wrapper.pid, signal.SIGKILL)
            wrapper.wait(timeout=10)

print("SIGTERM and SIGINT forwarding and cleanup: ok")
