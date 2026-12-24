"""Run the opt-in PrismDesk first-frame test on a disposable loopback host."""

import json
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import time


ROOT = Path(__file__).resolve().parents[1]


def executable(target, *args):
    """Ask Cargo for the artifact path, including when target-dir is overridden."""
    build = subprocess.run(
        ["cargo", *args, "--locked", "--offline", "--message-format=json-render-diagnostics"],
        cwd=ROOT, stdout=subprocess.PIPE, encoding="utf-8", check=True,
    )
    for line in build.stdout.splitlines():
        item = json.loads(line)
        if item.get("executable") and item["target"]["name"] == target:
            return item["executable"]
    raise SystemExit(f"Cargo did not produce {target}")


def wait_for_host(host, address):
    token = secrets.token_bytes(8)
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.settimeout(0.2)
        sock.connect(address)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            if host.poll() is not None:
                raise SystemExit(f"Test host stopped before startup ({host.returncode})")
            try:
                sock.send(b"PRMP" + token)
                if sock.recv(32) == b"PRMO" + token:
                    return
            except (TimeoutError, ConnectionRefusedError, ConnectionResetError):
                time.sleep(0.05)
    raise SystemExit("Test host did not answer the loopback probe")


def main():
    server = executable("prism-host", "build", "--release", "--workspace")
    test = executable("p2p_and_relay", "test", "-p", "prism-net",
                      "--test", "p2p_and_relay", "--no-run")
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        address = sock.getsockname()
    endpoint = f"{address[0]}:{address[1]}"
    password = secrets.token_hex(16)
    # Host output includes connection details. Only emit the frame summary.
    with subprocess.Popen(
        [server, "--bind", endpoint, "--password", password, "--view-only", "--test-pattern"],
        cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    ) as host:
        try:
            wait_for_host(host, address)
            result = subprocess.run(
                [test, "--ignored", "--exact", "probe_live_host", "--nocapture"],
                env=dict(os.environ, PRISM_ADDR=endpoint, PRISM_PASS=password),
                cwd=ROOT, capture_output=True, timeout=20,
            )
        finally:
            if host.poll() is None:
                host.terminate()
                try:
                    host.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    host.kill()

    # The Rust probe also accepts non-video items, so require a real keyframe.
    frame = re.search(
        rb"RECEIVED (?:PERSISTENT STREAM|LIVE VIDEO) FRAME #\d+ [1-9]\d*x[1-9]\d* "
        rb"codec=\w+ bytes=[1-9]\d* kf=true", result.stdout,
    )
    if result.returncode or not frame or b"1 passed" not in result.stdout:
        raise SystemExit("Loopback test failed or returned no video keyframe")
    print(frame.group().decode("ascii"))


if __name__ == "__main__":
    main()
