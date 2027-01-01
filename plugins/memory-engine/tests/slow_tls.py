"""A healthy memory-engine server that is slow to connect to, for the plugin's tests (#1438).

python3 -I slow_tls.py DIR. Serves TLS on 127.0.0.1 with the certificate DIR/cert.pem and the key DIR/key.pem, on a free port
written to DIR/port. It takes a connection at once and begins its TLS handshake DIR/delay seconds later, as a laptop sees
it whose VPN tunnel is still being set up. Then it answers at once: a context read with 200 and DIR/context.body, anything else with 204.
"""

import http.server
import os
import ssl
import sys
import time

DIR = sys.argv[1]
CONTEXT = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
CONTEXT.load_cert_chain(os.path.join(DIR, "cert.pem"), os.path.join(DIR, "key.pem"))


class Handler(http.server.BaseHTTPRequestHandler):
    def setup(self):
        with open(os.path.join(DIR, "delay")) as f:
            time.sleep(float(f.read()))
        self.request = CONTEXT.wrap_socket(self.request, server_side=True)
        super().setup()

    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        if self.path != "/lifecycle/context":
            self.send_response(204)
            self.end_headers()
            return
        with open(os.path.join(DIR, "context.body"), "rb") as f:
            body = f.read()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Server(http.server.ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        pass  # A client that gave up in the middle of the handshake.


server = Server(("127.0.0.1", 0), Handler)
with open(os.path.join(DIR, "port.tmp"), "w") as f:
    f.write("%d\n" % server.server_address[1])
os.replace(os.path.join(DIR, "port.tmp"), os.path.join(DIR, "port"))
server.serve_forever()
