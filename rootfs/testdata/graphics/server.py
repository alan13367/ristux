"""Gives a browser the pages of `graphics.sh`, and writes down what they say."""
import http.server
import os
import sys
import urllib.parse


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith("/say?"):
            with open(sys.argv[1], "a") as said:
                said.write(urllib.parse.unquote(self.path[5:]) + "\n")
            self.send_response(204)
            self.end_headers()
        else:
            super().do_GET()

    def log_message(self, *_):
        pass


os.chdir(os.path.dirname(os.path.abspath(__file__)))
http.server.ThreadingHTTPServer(("127.0.0.1", 8799), Handler).serve_forever()
