#!/usr/bin/env python3
"""Fake OAuth authorization server for the URL broker's test profile (block U3,
docs/designs/url-broker.md section 13). Stdlib only; run it as 'python3 -I scripts/fake-oauth.py'.

    fake-oauth.py [--port 47820] [--log <file.jsonl>] [--max-seconds 1800]

Serves 127.0.0.1:<port> (the controller's VMMATE_URL_BROKER_TEST_PORT, default 47820) and nothing
else:

  GET /authorize?...&redirect_uri=http://127.0.0.1:<cb>/callback/&state=<s>
      -> 302 to <redirect_uri>?code=<fresh code>&state=<s>
  anything else -> 400 or 404

redirect_uri must be a loopback callback on 127.0.0.1 with a port of at least 1024 and the
/callback/ path (RFC 8252 section 7.3); state is echoed as given (letters, digits, -, _ and ~ only).
Each code issued is appended to --log as one JSON line {"ts_ms", "code", "state", "cb"}, so
the e2e scenario can check the code the app received. It exits after --max-seconds.
"""

import argparse
import http.server
import json
import re
import secrets
import sys
import threading
import time
import urllib.parse

TOKEN = re.compile(r"[A-Za-z0-9_~-]{1,128}\Z")
CALLBACK = re.compile(r"http://127\.0\.0\.1:([0-9]{4,5})/callback/\Z")


def redirect_for(query):
    """(Location, code, state, callback port) for an /authorize query, or None when invalid."""
    q = urllib.parse.parse_qs(query, keep_blank_values=True, max_num_fields=32)
    uri = q.get("redirect_uri", [""])
    state = q.get("state", [""])
    if len(uri) != 1 or len(state) != 1 or q.get("response_type", ["code"]) != ["code"]:
        return None
    m = CALLBACK.match(uri[0])
    if not m or not 1024 <= int(m.group(1)) <= 65535 or not TOKEN.match(state[0]):
        return None
    code = secrets.token_urlsafe(16)
    return uri[0] + "?" + urllib.parse.urlencode({"code": code, "state": state[0]}), code, state[0], int(m.group(1))


class Handler(http.server.BaseHTTPRequestHandler):
    log_path = None
    lock = threading.Lock()

    def answer(self, status, location=None):
        self.send_response(status)
        if location:
            self.send_header("Location", location)
        self.send_header("Content-Length", "0")
        self.send_header("Connection", "close")
        self.end_headers()

    def do_GET(self):  # noqa: N802 - http.server's name
        u = urllib.parse.urlsplit(self.path)
        if u.path != "/authorize":
            return self.answer(404)
        r = redirect_for(u.query)
        if r is None:
            return self.answer(400)
        location, code, state, cb = r
        if self.log_path:
            with self.lock, open(self.log_path, "a") as f:
                f.write(json.dumps({"ts_ms": int(time.time() * 1000), "code": code, "state": state, "cb": cb}) + "\n")
        self.answer(302, location)

    def log_message(self, fmt, *args):
        sys.stderr.write("fake-oauth: " + (fmt % args) + "\n")


def main(argv):
    ap = argparse.ArgumentParser(description="fake OAuth server for the URL broker test profile")
    ap.add_argument("--port", type=int, default=47820)
    ap.add_argument("--log")
    ap.add_argument("--max-seconds", type=float, default=1800)
    a = ap.parse_args(argv)
    if not 1024 <= a.port <= 65535:
        ap.error("--port must be 1024-65535")
    Handler.log_path = a.log
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", a.port), Handler)
    srv.daemon_threads = True
    t = threading.Timer(a.max_seconds, srv.shutdown)
    t.daemon = True
    t.start()
    print(f"fake-oauth: serving http://127.0.0.1:{a.port}/authorize", flush=True)
    srv.serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
