#!/usr/bin/env python3
"""Run one repository acceptance driver with bounded lifetime and captured diagnostics."""

import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import tempfile


def main(command):
    root = Path(__file__).resolve().parent.parent
    env = os.environ.copy()
    env.pop("PYTHONOPTIMIZE", None)
    profile_setting = env.get("LLVM_PROFILE_FILE")
    prefix = f"mo-test-driver-{os.getpid()}-"
    profile = None
    if profile_setting:
        profile = root / profile_setting
        env["LLVM_PROFILE_FILE"] = str(profile.with_name(prefix + profile.name))
    with tempfile.TemporaryFile() as log:
        child = subprocess.Popen(
            command,
            cwd=root,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            env=env,
        )
        try:
            status = child.wait(timeout=360)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.wait()
            print(f"{command[0]} exceeded 360 seconds", file=sys.stderr)
            status = 1
        finally:
            if profile is not None:
                for path in profile.parent.glob(f"{prefix}*.profraw"):
                    mode = path.stat().st_mode
                    if not mode & stat.S_IRUSR:
                        path.chmod(stat.S_IMODE(mode) | stat.S_IRUSR)
        if status:
            log.seek(0)
            sys.stderr.buffer.write(log.read())
        return int(status != 0)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
