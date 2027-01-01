"""A stand-in for the memory-engine event route, for the plugin's tests.

python3 -I stub_server.py DIR. Binds 127.0.0.1 on a free port and writes it to DIR/port. Every answer is read from
files in DIR at request time, so a test changes the stub's behaviour by writing them:

- DIR/status: the status for POST /lifecycle/events (default 204);
- DIR/token: when present, any other Authorization than "Bearer <token>" gets 401.

As on the server, a POST /lifecycle/events without an ME-Event-Id gets 400 once its token passed (#1363). It is a line in DIR/probes, the
size of its body, and nothing else.

POST /lifecycle/context (#1030) is the session-start read. It is recorded as DIR/ctx/<n>.headers and DIR/ctx/<n>.body, never in
DIR/log, and answered from DIR/context.status (default 200), DIR/context.body and DIR/context.type (default
application/json), after DIR/context.delay seconds when that file is present. The token check applies as above.

POST /lifecycle/memory-files (#1432) is recorded as DIR/files/<n>.headers and DIR/files/<n>.body, never in DIR/log, and answered
with the status in DIR/files.status (default 204), after DIR/files.delay seconds. The token check applies as above.

Any other request (another path, or GET) is answered 404 and recorded as DIR/other/<k>.headers and a
"<ms since epoch> <method> <path>" line in DIR/other.log, never in DIR/log.

Each request is saved as DIR/req/<n>.headers and DIR/req/<n>.body, and logged in DIR/log as
"<ms since epoch> <status> <ME-Event-Id>".
"""

import http.server
import os
import sys
import threading
import time

DIR = sys.argv[1]
LOCK = threading.Lock()
STATE = {"n": 0, "other": 0}


def read(name, default):
    try:
        with open(os.path.join(DIR, name)) as f:
            return f.read().strip()
    except OSError:
        return default


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def answer(self, status, extra=()):
        self.send_response(status)
        for name, value in extra:
            self.send_header(name, value)
        if status not in (204, 304):
            self.send_header("Content-Length", "0")
        self.end_headers()

    def record_other(self):
        with LOCK:
            STATE["other"] += 1
            k = STATE["other"]
            os.makedirs(os.path.join(DIR, "other"), exist_ok=True)
            with open(os.path.join(DIR, "other", "%d.headers" % k), "w") as f:
                f.write(str(self.headers))
            with open(os.path.join(DIR, "other.log"), "a") as f:
                f.write("%d %s %s\n" % (time.time() * 1000, self.command, self.path))

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        token = read("token", None)
        if self.path == "/lifecycle/context":
            self.context(body, token)
            return
        if self.path == "/lifecycle/memory-files":
            self.memory_files(body, token)
            return
        if self.path != "/lifecycle/events":
            self.record_other()
            self.answer(404)
            return
        if token is not None and self.headers.get("Authorization") != "Bearer " + token:
            status = 401
        else:
            status = int(read("status", "204"))
        event_id = self.headers.get("ME-Event-Id", "-")
        if event_id == "-" and status != 401:
            with LOCK, open(os.path.join(DIR, "probes"), "a") as f:
                f.write("%d\n" % len(body))
            self.answer(400)
            return
        with LOCK:
            STATE["n"] += 1
            n = STATE["n"]
            os.makedirs(os.path.join(DIR, "req"), exist_ok=True)
            with open(os.path.join(DIR, "req", "%d.headers" % n), "w") as f:
                f.write(str(self.headers))
            with open(os.path.join(DIR, "req", "%d.body" % n), "wb") as f:
                f.write(body)
            with open(os.path.join(DIR, "log"), "a") as f:
                f.write("%d %d %s\n" % (time.time() * 1000, status, event_id))
        extra = []
        if 300 <= status < 400:
            extra.append(("Location", "/moved"))
        self.answer(status, extra)

    def memory_files(self, body, token):
        with LOCK:
            STATE["files"] = STATE.get("files", 0) + 1
            n = STATE["files"]
            os.makedirs(os.path.join(DIR, "files"), exist_ok=True)
            with open(os.path.join(DIR, "files", "%d.headers" % n), "w") as f:
                f.write(str(self.headers))
            with open(os.path.join(DIR, "files", "%d.body" % n), "wb") as f:
                f.write(body)
        if token is not None and self.headers.get("Authorization") != "Bearer " + token:
            self.answer(401)
            return
        time.sleep(float(read("files.delay", "0")))
        self.answer(int(read("files.status", "204")))

    def context(self, body, token):
        with LOCK:
            STATE["ctx"] = STATE.get("ctx", 0) + 1
            n = STATE["ctx"]
            os.makedirs(os.path.join(DIR, "ctx"), exist_ok=True)
            with open(os.path.join(DIR, "ctx", "%d.headers" % n), "w") as f:
                f.write(str(self.headers))
            with open(os.path.join(DIR, "ctx", "%d.body" % n), "wb") as f:
                f.write(body)
        delay = float(read("context.delay", "0"))
        if delay:
            time.sleep(delay)
        if token is not None and self.headers.get("Authorization") != "Bearer " + token:
            self.answer(401)
            return
        status = int(read("context.status", "200"))
        payload = read("context.body", "").encode()
        self.send_response(status)
        self.send_header("Content-Type", read("context.type", "application/json"))
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        self.record_other()
        self.answer(404)


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(os.path.join(DIR, "port.tmp"), "w") as f:
    f.write("%d\n" % server.server_address[1])
os.replace(os.path.join(DIR, "port.tmp"), os.path.join(DIR, "port"))
server.serve_forever()
