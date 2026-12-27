#!/usr/bin/env python3
"""Draw one example widget with a packaged widget host, as the runner user.

Usage: smoke-widget-host.py BIN_DIRECTORY SCRIPT
"""

import hashlib
from pathlib import Path
import platform
import struct
import subprocess
import sys
import threading

WIDTH, HEIGHT = 720, 336
SECONDS = 30


def check(condition, message):
    if not condition:
        raise SystemExit(message)


def main():
    program = (Path(sys.argv[1]) / "bkpr-widget-host").resolve(strict=True)
    script = Path(sys.argv[2]).read_bytes()
    print(f"{hashlib.sha256(program.read_bytes()).hexdigest()}  {program}")

    host = subprocess.Popen(
        [program], env={}, cwd="/", stdin=subprocess.PIPE, stdout=subprocess.PIPE
    )
    # A host that hangs ends the reads below.
    timer = threading.Timer(SECONDS, host.kill)
    timer.start()
    try:
        def read(count):
            data = host.stdout.read(count)
            check(len(data) == count, "the host ended early")
            return data

        def numbers(count):
            return struct.unpack(f"<{count}I", read(4 * count))

        # The script, a surface at 1.5 pixels a point, and one frame.
        host.stdin.write(b"w %d\n%s" % (len(script), script))
        host.stdin.write(b"s %d %d 1500000 480000000\nf 33000\n" % (WIDTH, HEIGHT))
        host.stdin.flush()
        status = read(1)[0]
        check(status == 0, f"the host didn't draw: status {status}")
        _next, height, count = numbers(3)
        check(height > 0 and 1 <= count <= 64, f"height {height}, {count} rectangles")
        colors = set()
        for _ in range(count):
            x0, y0, x1, y1 = numbers(4)
            check(x0 < x1 <= WIDTH and y0 < y1 <= HEIGHT, "a rectangle is off the surface")
            colors.update(struct.iter_unpack("4B", read((x1 - x0) * (y1 - y0) * 4)))
        check(len(colors) > 16, f"only {len(colors)} colors: the card is missing")

        # It waits for the next request now, inside the sandbox.
        lines = Path(f"/proc/{host.pid}/status").read_text().splitlines()
        state = {name: value.strip() for name, value in (line.split(":", 1) for line in lines)}
        check((state["Seccomp"], state["NoNewPrivs"]) == ("2", "1"), "the sandbox is off")

        host.stdin.close()
        check(host.wait(SECONDS) == 0, f"exit {host.returncode}")
    finally:
        timer.cancel()
        host.kill()
        host.wait()
    print(f"{platform.machine()}: drew {count} rectangles in {len(colors)} colors, sandboxed")


main()
