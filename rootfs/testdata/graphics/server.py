"""Gives a browser the pages of `graphics_check` and its films, and writes down what they say.

Usage: server.py NOTES FILMS"""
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

    def translate_path(self, path):
        film = os.path.join(sys.argv[2], os.path.basename(path.split("?")[0]))
        return film if os.path.isfile(film) else super().translate_path(path)

    def log_message(self, *_):
        pass


os.chdir(os.path.dirname(os.path.abspath(__file__)))
http.server.ThreadingHTTPServer(("127.0.0.1", 8799), Handler).serve_forever()
