"""Selective receipt withholding for the Android terminal smoke."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import os
import select
import struct
import threading


@contextmanager
def withhold_input_reply(source, output, helper, body):
    """Relay the real Yamux session while withholding one armed input response."""
    armed, stopped = threading.Event(), threading.Event()
    evidence = {"enter_requests": 0}

    def pump():
        buffers = {source: bytearray(), helper: bytearray()}
        held_reply = bytearray()
        requests = {}
        target = None
        while not stopped.is_set():
            readable, _, _ = select.select([source, helper], [], [], 0.1)
            for fd in readable:
                data = os.read(source, 64 * 1024) if fd == source else helper.recv(64 * 1024)
                if not data:
                    return
                buffer = buffers[fd]
                buffer.extend(data)
                while len(buffer) >= 12:
                    version, kind, _, stream, length = struct.unpack_from("!BBHII", buffer)
                    if version != 0 or kind > 3 or length > 16 * 1024 * 1024:
                        raise RuntimeError('Invalid Yamux frame in receipt-withholding fixture')
                    end = 12 + (length if kind == 0 else 0)
                    if len(buffer) < end:
                        break
                    frame = bytes(buffer[:end])
                    del buffer[:end]
                    if fd == source:
                        if armed.is_set() and kind == 0 and length:
                            request = requests.setdefault(stream, bytearray())
                            request.extend(frame[12:])
                            if len(request) >= 24:
                                size = int.from_bytes(request[12:16], "little")
                                if request.startswith(b"BKPR") and request[8] == 1:
                                    if len(request) >= 24 + size:
                                        if b"Enter\x00" in request[24:]:
                                            evidence["enter_requests"] += 1
                                        if body in request[24:]:
                                            if target is not None:
                                                raise RuntimeError("The app automatically replayed the armed request")
                                            target = evidence["input_stream"] = stream
                                        del requests[stream]
                                else:
                                    del requests[stream]
                        helper.sendall(frame)
                    elif stream == target:
                        if kind == 0 and length:
                            held_reply.extend(frame[12:])
                            if len(held_reply) >= 24 and not evidence.get("withheld_reply_bytes"):
                                if held_reply[:4] != b"BKPR" or held_reply[8] != 2:
                                    raise RuntimeError("The withheld input reply was not a native response")
                                size = int.from_bytes(held_reply[12:16], "little")
                                if len(held_reply) >= 24 + size:
                                    evidence["withheld_reply_bytes"] = 24 + size
                    else:
                        remaining = memoryview(frame)
                        while remaining:
                            remaining = remaining[os.write(output, remaining):]

    with ThreadPoolExecutor(max_workers=1) as executor:
        future = executor.submit(pump)

        def state():
            if future.done():
                future.result()
            return dict(evidence)

        try:
            yield armed.set, state
        finally:
            stopped.set()
            future.result(timeout=5)
