#!/usr/bin/env python3
"""Exercise the macOS transport between two temporary stores. Requires ./build.sh."""
import os
from pathlib import Path
import subprocess
import tempfile
import time

app = Path.home() / "Applications/OpenBoard.app/Contents/MacOS/OpenBoard"
with tempfile.TemporaryDirectory(prefix="openboard-peer-", dir="/tmp") as work:
    def environment(role):
        return {**os.environ, "APP_STORE": f"{work}/{role}.sqlite", "APP_PEER_PROBE": role}

    with subprocess.Popen([app], env=environment("server")) as server:
        try:
            deadline = time.monotonic() + 10
            while not Path(work, "code").exists():
                if server.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError("Test listener did not become ready.")
                time.sleep(0.05)
            sockets = subprocess.check_output(
                ["/usr/sbin/lsof", "-nP", "-a", "-p", str(server.pid), "-iTCP", "-sTCP:LISTEN", "-Fn"],
                text=True,
            ).splitlines()
            listeners = [field[1:] for field in sockets if field.startswith("n")]
            if listeners != ["127.0.0.1:47821"]:
                raise RuntimeError("The test process did not bind exclusively to the loopback address.")
            print("Verified sole listening socket on 127.0.0.1:47821.", flush=True)
            subprocess.run([app], env=environment("client"), check=True, timeout=40)
            if server.wait(timeout=10) != 0:
                raise RuntimeError("Server verification failed.")
        finally:
            if server.poll() is None:
                server.terminate()
