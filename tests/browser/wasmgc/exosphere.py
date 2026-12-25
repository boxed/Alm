#!/usr/bin/env python3
"""Exosphere on JavaScript and on wasm-gc in headless Chrome.

    ./exosphere.py

A real application (a `Browser.application` on elm-ui, 31 flags, six ports)
started from its own `index.html` and `ports.js`, once with alm's JavaScript
and once with the wasm-gc module behind `host.js`. Three seconds in, the two
pages must have the same text, as many elements and the same title, and
neither an error.

Needs the checkout `compile-bench/run.py` makes (`.almtmp/checkouts`), and
Google Chrome.
"""
import base64, functools, http.server, json, os, pathlib, re, subprocess, sys, threading
HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent.parent
EXO = ROOT / ".almtmp/checkouts/exosphere-exosphere"
ALM = os.environ.get("ALM", str(ROOT / "target/release/alm"))
CHROME = os.environ.get("CHROME", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
if not EXO.exists():
    sys.exit(f"no checkout at {EXO}: `python3 compile-bench/check.py` makes it")
SITE = HERE / "work" / "exosphere"
SITE.mkdir(parents=True, exist_ok=True)
for name in ("ports.js", "config.js", "cloud_configs.js", "assets", "fonts", "banners.json"):
    link = SITE / name
    if not link.exists() and (EXO / name).exists():
        link.symlink_to(EXO / name)
for arguments in (["--output=" + str(SITE / "app.js")], ["--target=wasm-gc", "--output=" + str(SITE / "app.wasm")]):
    done = subprocess.run([ALM, "make", "src/Exosphere.elm"] + arguments, cwd=EXO, capture_output=True, text=True)
    if "Success" not in done.stdout:
        sys.exit(done.stdout[-2000:] + done.stderr[-2000:])
ports = sorted(set(re.findall(r"app\.ports\.(\w+)", (EXO / "ports.js").read_text())))
index = (EXO / "index.html").read_text()
shim = "<script>window.requestAnimationFrame=function(f){return window.setTimeout(function(){f(performance.now());},16);};window.cancelAnimationFrame=window.clearTimeout;window.__errors=[];window.addEventListener('error',function(e){window.__errors.push(String(e.message)+' :: '+String(e.error&&e.error.stack).slice(0,1500));});</script>"
report = "<script>setTimeout(function(){var pre=document.createElement('pre');pre.id='results';pre.textContent=JSON.stringify({errors:window.__errors,text:document.body.textContent.replace(/\\s+/g,' ').slice(0,200000),nodes:document.querySelectorAll('*').length,title:document.title});document.body.appendChild(pre);},3000);</script>"
old = '<script type="text/javascript" src="./elm-web.js"></script>'
assert old in index
host = (HERE / "host.js").read_text()
start = ("<script>" + host + "</script><script>window.Elm = { Exosphere: { init: function (o) { return AlmWasm.startSync(Uint8Array.from(atob('"
         + base64.b64encode((SITE / "app.wasm").read_bytes()).decode()
         + "'), function (c) { return c.charCodeAt(0); }), { node: o.node, flags: o.flags, ports: " + json.dumps(ports) + " }); } } };</script>")
(SITE / "js.html").write_text(index.replace(old, shim + '<script src="./app.js"></script>').replace("</body>", report + "</body>"))
(SITE / "wasm.html").write_text(index.replace(old, shim + start).replace("</body>", report + "</body>"))

class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *a): pass
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=str(SITE)))
threading.Thread(target=server.serve_forever, daemon=True).start()
out = {}
try:
    for name in ("js", "wasm"):
        done = subprocess.run([CHROME, "--headless=new", "--disable-gpu", "--window-size=1200,900", "--virtual-time-budget=20000", "--dump-dom",
                               f"http://127.0.0.1:{server.server_address[1]}/{name}.html"], capture_output=True, text=True, timeout=60)
        found = re.findall(r'<pre id="results">(.*?)</pre>', done.stdout, re.S)
        import html
        out[name] = json.loads(html.unescape(found[-1])) if found else {"errors": ["no results"], "text": done.stdout[-400:] + done.stderr[-400:], "nodes": 0, "title": ""}
finally:
    server.shutdown()
for name, r in out.items():
    print(f"== {name}: {r['nodes']} elements, title {r['title']!r}, errors {[e[:1400] for e in r['errors'][:3]]}")
    print("   ", len(r["text"]), "chars; ends:", r["text"][-420:-160])
same = all(out["js"][key] == out["wasm"][key] for key in ("text", "nodes", "title"))
print("the two pages are the same" if same else "the two pages DIFFER")
sys.exit(0 if same and not out["js"]["errors"] and not out["wasm"]["errors"] and out["wasm"]["nodes"] > 50 else 1)
