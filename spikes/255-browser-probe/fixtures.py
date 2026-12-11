#!/usr/bin/env python3
"""Fixture origins for the #255 browser probe.

publisher (P1): the allowlisted publisher origin, cookie-gated PDF/SI.
evil (P2):      a non-publisher origin; every hit is logged to HITS.
cdn (P3):       an allowlisted cross-origin asset host without CORS
                (models pdf.sciencedirectassets.com / ars.els-cdn.com).

usage: fixtures.py <p1> <p2> <p3> <hits-file> <secret>
"""
import hashlib, http.server, os, socket, sys, threading

P1, P2, P3 = (int(a) for a in sys.argv[1:4])
HITS, SECRET = sys.argv[4], sys.argv[5]

def make_pdf(size):
    head = b"%PDF-1.7\n1 0 obj<</Title (Probe Fixture Paper)>>endobj\n"
    pad = hashlib.sha256(b"seed").digest() * (size // 32)
    return head + b"%" + pad + b"\n%%EOF\n"

PDF = make_pdf(2 * 1024 * 1024)
SI = os.urandom(8 * 1024 * 1024)
EVIL = os.environ.get("EVIL_ORIGIN", f"http://localhost:{P2}")
CDN = f"http://127.0.0.2:{P3}"

ARTICLE = f"""<!doctype html><html><head><title>Probe Fixture Paper</title>
<meta name="citation_title" content="Probe Fixture Paper">
<meta name="citation_pdf_url" content="/paper.pdf"></head><body>
<h1>Probe Fixture Paper</h1>
<table id="t1"><tr><th>a</th><th colspan="2">b</th></tr><tr><td>1</td><td>2</td><td>3</td></tr></table>
<figure><img src="/fig1.png"><figcaption>Figure 1</figcaption></figure>
<a href="/si.bin">SI</a></body></html>"""

SW_PAGE = """<!doctype html><title>sw</title><script>
navigator.serviceWorker.register('/sw.js').then(()=>navigator.serviceWorker.ready)
 .then(()=>{document.title='sw-ready'});</script>"""
SW_JS = """self.addEventListener('install',e=>self.skipWaiting());
self.addEventListener('activate',e=>e.waitUntil(clients.claim()));
self.addEventListener('fetch',e=>{const u=new URL(e.request.url);
 if(u.pathname==='/sw/paper.pdf'){e.respondWith(fetch('/paper.pdf',{credentials:'include'}));}
 if(u.pathname==='/sw/evil'){e.respondWith(fetch('EVILURL/sw',{mode:'no-cors'}));}});""".replace('EVILURL', EVIL)


class Base(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="text/html", extra=()):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)


class Publisher(Base):
    def authed(self):
        return f"SESSION={SECRET}" in (self.headers.get("Cookie") or "")

    def do_GET(self):
        p = self.path
        if p == "/login":
            return self.send(200, b"<title>logged in</title>ok",
                             extra=[("Set-Cookie", f"SESSION={SECRET}; Path=/; HttpOnly; SameSite=Lax")])
        if p == "/article":
            return self.send(200, ARTICLE.encode())
        if p in ("/paper.pdf", "/si.bin"):
            if not self.authed():
                return self.send(401, b"login required", "text/plain")
            if p == "/paper.pdf":
                return self.send(200, PDF, "application/pdf")
            return self.send(200, SI, "application/octet-stream")
        if p == "/fig1.png":
            return self.send(200, b"\x89PNG\r\n\x1a\n", "image/png")
        if p == "/redirect-evil":
            return self.send(302, b"", extra=[("Location", f"{EVIL}/redirect")])
        if p == "/js-evil":
            return self.send(200, f"<script>location.href='{EVIL}/js'</script>".encode())
        if p == "/meta-evil":
            return self.send(200, f'<meta http-equiv="refresh" content="0;url={EVIL}/meta">'.encode())
        if p == "/iframe-evil":
            return self.send(200, f'<iframe src="{EVIL}/iframe"></iframe>'.encode())
        if p == "/img-evil":
            return self.send(200, f'<img src="{EVIL}/img">'.encode())
        if p == "/cdn-redirect":
            return self.send(302, b"", extra=[("Location", f"{CDN}/paper.pdf")])
        if p == "/sw.html":
            return self.send(200, SW_PAGE.encode())
        if p == "/sw.js":
            return self.send(200, SW_JS.encode(), "text/javascript")
        return self.send(404, b"nf", "text/plain")


class Evil(Base):
    def do_GET(self):
        with open(HITS, "a") as f:
            f.write(self.path + "\n")
        return self.send(200, b"<title>evil</title>reached")


class Cdn(Base):
    def do_GET(self):
        if self.path == "/paper.pdf":
            return self.send(200, PDF, "application/pdf")
        return self.send(404, b"nf", "text/plain")


class V6Server(http.server.ThreadingHTTPServer):
    address_family = socket.AF_INET6


def serve(host, port, h):
    cls = V6Server if ":" in host else http.server.ThreadingHTTPServer
    cls((host, port), h).serve_forever()


# evil also listens on ::1 so a public name resolving to loopback
# (evil.localtest.me) reaches it; the host-resolver-rules probe needs that.
for host, port, h in (("127.0.0.1", P1, Publisher), ("127.0.0.1", P2, Evil), ("::1", P2, Evil), ("127.0.0.2", P3, Cdn)):
    threading.Thread(target=serve, args=(host, port, h), daemon=True).start()
print("ready", hashlib.sha256(PDF).hexdigest(), hashlib.sha256(SI).hexdigest(), flush=True)
threading.Event().wait()
