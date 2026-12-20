"""Serve a directory over HTTPS (tests of kpkg): serve.py DIR CERT KEY PORTFILE.
Listens on 127.0.0.1 at a free port, which it writes to PORTFILE."""
import functools, http.server, ssl, sys
d, cert, key, portfile = sys.argv[1:]
class H(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *a): pass
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(H, directory=d))
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(cert, key)
srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
open(portfile, "w").write(str(srv.server_address[1]))
srv.serve_forever()
