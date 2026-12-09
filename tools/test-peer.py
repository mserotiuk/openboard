#!/usr/bin/env python3
"""Exercise the macOS transport between two temporary stores. Checks the default build and opts in to the test probe."""
import os
from pathlib import Path
import subprocess
import tempfile
import time

build = Path(__file__).resolve().parents[1] / "build.sh"
installed = Path.home() / "Applications/OpenBoard.app/Contents/MacOS/OpenBoard"
shortcut = Path.home() / ".local/bin/openboard"


def installed_state(path):
    try:
        info = path.lstat()
        return (info.st_ino, info.st_size, info.st_mtime_ns)
    except FileNotFoundError:
        return None


with tempfile.TemporaryDirectory(prefix="openboard-peer-", dir="/tmp") as work:
    before = [installed_state(path) for path in (installed, shortcut)]
    shipping = Path(work, "openboard")
    app = Path(work, "peer-probe")
    for destination, flags in [(shipping, []), (app, ["--test-tools"])]:
        subprocess.run([build, *flags], env={**os.environ, "OPENBOARD_BUILD_OUTPUT": str(destination)}, check=True)
    if before != [installed_state(path) for path in (installed, shortcut)]:
        raise RuntimeError("The probe builds changed the regular installation.")
    # The shipping CLI handles help even if a probe role is present. A build
    # containing TEST_TOOLS enters the probe instead and rejects the unknown role.
    store = f"{work}/shipping.sqlite"
    subprocess.run([shipping, "--store", store, "help"], check=True, stdout=subprocess.DEVNULL,
                   env={**os.environ, "APP_STORE": store, "APP_PEER_PROBE": "unknown"})
    print("Default binary excludes the peer probe. Regular installation preserved.", flush=True)
    cli = Path(work, "tailscale")
    # Select an address absent from this machine so the refusal test is repeatable.
    addresses = set(subprocess.check_output(["/sbin/ifconfig"], text=True).split())
    absent = next(f"100.64.0.{i}" for i in range(1, 255) if f"100.64.0.{i}" not in addresses)
    cli.write_text(f'#!/bin/sh\n[ "$*" = "ip -4" ] || exit 1\n'
                   f'if [ "$APP_PEER_PROBE" = stalled-cli ]; then echo $$ > "{work}/stalled-pid"; exec /bin/sleep 8; fi\n'
                   f'touch "{work}/cli-called"\necho {absent}\n')
    cli.chmod(0o700)

    def environment(role):
        return {**os.environ, "APP_STORE": f"{work}/{role}.sqlite", "APP_PEER_PROBE": role, "PATH": work + os.pathsep + os.environ["PATH"]}

    subprocess.run([app], env=environment("stalled-cli"), check=True, timeout=13)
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
            if not Path(work, "cli-called").exists():
                raise RuntimeError("Listener did not ask Tailscale for its address.")
            if server.wait(timeout=10) != 0:
                raise RuntimeError("Server verification failed.")
        finally:
            if server.poll() is None:
                server.terminate()
