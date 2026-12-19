#!/usr/bin/env python3
"""Serves web/ on http://127.0.0.1:8000 with Cache-Control: no-cache, so the browser always picks up
updated page code (modules, the wasm engine). The model weights are kept by WebLLM in the browser's
Cache Storage and are not affected.   python3 scripts/serve.py [port]"""
import functools, http.server, os, sys

class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map = {**http.server.SimpleHTTPRequestHandler.extensions_map, '.wasm': 'application/wasm', '.js': 'text/javascript', '.mjs': 'text/javascript'}
    def end_headers(self):
        self.send_header('Cache-Control', 'no-cache')
        super().end_headers()

port = int(sys.argv[1]) if len(sys.argv) > 1 else 8000
web = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'web')
http.server.ThreadingHTTPServer(('127.0.0.1', port), functools.partial(Handler, directory=web)).serve_forever()
