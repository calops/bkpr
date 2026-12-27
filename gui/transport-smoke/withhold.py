"""Relay one helper connection, and drop its replies once it has carried a given text.

withhold.py TEXT_FILE COMMAND…   (each dispatch of the text adds a line to TEXT_FILE.log)
"""

import os
import subprocess
import sys
import threading

path, *command = sys.argv[1:]
with open(path, "rb") as source:
    text = source.read()
helper = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
withheld = threading.Event()


def replies():
    while data := os.read(helper.stdout.fileno(), 65536):
        if not withheld.is_set():
            os.write(1, data)
    if not withheld.is_set():
        # The client may wait for the channel to close before it closes its own side.
        os._exit(helper.wait())


threading.Thread(target=replies, daemon=True).start()
tail = b""
while data := os.read(0, 65536):
    seen = tail + data
    if count := seen.count(text):
        withheld.set()
        with open(path + ".log", "a") as log:
            log.write("dispatched\n" * count)
        tail = b""
    else:
        tail = seen[-(len(text) - 1):]
    helper.stdin.write(data)
    helper.stdin.flush()
helper.stdin.close()
sys.exit(helper.wait())
