"""Direct-IP controller (plaintext, no key exchange) for the #17407 screenshot case.

Logs in with the permanent password (from RD_PW, never argv), waits for video,
then asks for a screenshot of display 0 and of a display the host does not
have, and reports what comes back for each request and how fast.
"""
import hashlib
import json
import os
import socket
import sys
import time

import message_pb2 as pb


def frame(data):
    n = len(data)
    if n <= 0x3F:
        head = (n << 2).to_bytes(1, "little")
    elif n <= 0x3FFF:
        head = ((n << 2) | 1).to_bytes(2, "little")
    elif n <= 0x3FFFFF:
        head = ((n << 2) | 2).to_bytes(3, "little")
    else:
        head = ((n << 2) | 3).to_bytes(4, "little")
    return head + data


class Conn:
    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        self.buf = b""

    def _need(self, n, deadline):
        while len(self.buf) < n:
            left = deadline - time.time()
            if left <= 0:
                raise TimeoutError
            self.sock.settimeout(left)
            chunk = self.sock.recv(1 << 20)
            if not chunk:
                raise EOFError("peer closed the connection")
            self.buf += chunk

    def recv(self, timeout):
        deadline = time.time() + timeout
        self._need(1, deadline)
        head_len = (self.buf[0] & 3) + 1
        self._need(head_len, deadline)
        n = int.from_bytes(self.buf[:head_len], "little") >> 2
        self._need(head_len + n, deadline)
        data = self.buf[head_len:head_len + n]
        self.buf = self.buf[head_len + n:]
        msg = pb.Message()
        msg.ParseFromString(data)
        return msg

    def send(self, msg):
        self.sock.sendall(frame(msg.SerializeToString()))


def main():
    out_dir = sys.argv[1]
    out = {"events": []}
    t0 = time.time()

    def note(kind, value=""):
        out["events"].append({"t": round(time.time() - t0, 2), kind: value})

    conn = Conn(21118)
    while True:
        msg = conn.recv(15)
        kind = msg.WhichOneof("union")
        if kind == "hash":
            break
        note("pre_login", kind)
    pw = os.environ["RD_PW"].encode()
    first = hashlib.sha256(pw + msg.hash.salt.encode()).digest()
    login = pb.Message()
    lr = login.login_request
    lr.username = "127.0.0.1"
    lr.password = hashlib.sha256(first + msg.hash.challenge.encode()).digest()
    lr.my_id = "e2eprobe"
    lr.my_name = "e2eprobe"
    lr.version = "1.5.4"
    lr.my_platform = "Windows"
    conn.send(login)

    deadline = time.time() + 30
    while True:
        msg = conn.recv(max(1, deadline - time.time()))
        kind = msg.WhichOneof("union")
        if kind == "login_response":
            if msg.login_response.WhichOneof("union") == "error":
                out["login"] = "error: " + msg.login_response.error
                print(json.dumps(out))
                return
            out["login"] = "ok"
            out["displays"] = len(msg.login_response.peer_info.displays)
            break
        if kind == "test_delay":
            conn.send(msg)
        elif kind == "message_box":
            note("message_box", msg.message_box.title + ": " + msg.message_box.text)

    out["video"] = False
    deadline = time.time() + 30
    while time.time() < deadline:
        try:
            msg = conn.recv(deadline - time.time())
        except TimeoutError:
            break
        kind = msg.WhichOneof("union")
        if kind == "test_delay":
            conn.send(msg)
        elif kind == "video_frame":
            out["video"] = True
            break
        elif kind == "message_box":
            note("message_box", msg.message_box.title + ": " + msg.message_box.text)

    out["screenshot"] = {}
    for display, sid in ((0, "e2e-display-0"), (7, "e2e-display-7")):
        req = pb.Message()
        req.screenshot_request.display = display
        req.screenshot_request.sid = sid
        sent = time.time()
        conn.send(req)
        note("sent", "screenshot_request display=%d sid=%s" % (display, sid))
        result = None
        deadline = sent + 20
        while time.time() < deadline:
            try:
                msg = conn.recv(deadline - time.time())
            except TimeoutError:
                break
            kind = msg.WhichOneof("union")
            if kind == "test_delay":
                conn.send(msg)
            elif kind == "screenshot_response":
                r = msg.screenshot_response
                result = {
                    "sid": r.sid,
                    "msg": r.msg,
                    "png_bytes": len(r.data),
                    "after_s": round(time.time() - sent, 2),
                }
                if r.data:
                    with open(os.path.join(out_dir, "screenshot-display-%d.png" % display), "wb") as f:
                        f.write(r.data)
                break
            elif kind == "message_box":
                note("message_box", msg.message_box.title + ": " + msg.message_box.text)
        out["screenshot"][str(display)] = result
    print(json.dumps(out))


if __name__ == "__main__":
    main()
