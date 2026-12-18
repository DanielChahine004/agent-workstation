"""The add-on's own server: started by the dashboard server as `command`, listens on $PORT, answers /api/*."""
import http.server
import json
import os


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def reply(self, obj):
        b = json.dumps(obj).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path.startswith("/api/split"):   # a header value with a bare newline: it would end the head early and start the body
            self.wfile.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\nX-Evil: 1\n\n<script>1</script>\r\nContent-Length: 3\r\n\r\nabc")
            return
        if self.path.startswith("/api/html"):   # an answer whose own type is a document: the core must still sandbox it
            b = b"<script>parent.document.title='pwned'</script>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
            return
        self.reply({"ok": True, "name": os.environ["JOB_APP_NAME"], "pid": os.getpid(), "path": self.path, "cwd": os.getcwd(),
                    "secret_sent": self.headers.get("X-Job-App-Secret"), "secret_env": os.environ.get("JOB_APP_SECRET"), "port": os.environ["PORT"]})

    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0))
        self.reply({"ok": True, "echo": self.rfile.read(n).decode(), "type": self.headers.get("Content-Type"), "path": self.path})

    def log_message(self, *a):
        pass


with open("started.txt", "w") as f:
    f.write(str(os.getpid()))
http.server.HTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
