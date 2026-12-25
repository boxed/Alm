#!/usr/bin/env python3
"""The same elm-ui program compiled to JavaScript and to wasm-gc, in a real browser.

    ./run.py            # build both, run both in headless Chrome, compare
    ./run.py -v         # also print every difference, not the first few of each step

Each page does the same steps (`STEPS`) to the program and after each writes
down everything on the page: every element with its attributes, what its form
controls show, and where the browser put it. The two records must be the same.

Then the two programs of `tests/browser` (the ones `../run.sh` compares with
elm's own output), compiled to wasm-gc and put through their harnesses: a
`Browser.element` with ports from a file, a `Browser.application` over http.

Needs Google Chrome; `CHROME=<path>` to say where it is.
"""
import base64, functools, html, http.server, json, os, pathlib, re, subprocess, sys, threading

HERE = pathlib.Path(__file__).resolve().parent
ALM = os.environ.get("ALM", str(HERE.parent.parent.parent / "target" / "release" / "alm"))
CHROME = os.environ.get("CHROME", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
WORK = HERE / "work"

STEPS = [
    # the counter page
    ["click", "#up"], ["click", "#up"], ["click", "#up"], ["click", "#down"], ["click", "#reset"], ["click", "#down"],
    ["click", "#theme"],
    # elm-ui's inputs
    ["click", "#form"],
    ["type", "#name", "Ada"], ["type", "#name", "Ada Lovelace"], ["type", "#password", "secret"],
    ["type", "#notes", "first line\nsecond"], ["click", "#agree"], ["click", "#agree"], ["click", "#agree"],
    ["click", "#size [role=radio]:nth-child(3)"], ["click", "#size [role=radio]:nth-child(1)"],
    ["change", "#level", "7"], ["change", "#level", "0"],
    # keyed and lazy rows, a table, a key press
    ["click", "#names"],
    ["click", "#name-1"], ["click", "#none"], ["click", "#name-2"], ["click", "#remove"],
    ["type", "#draft", "barbara"], ["key", "#draft", "a"], ["key", "#draft", "Enter"],
    ["type", "#draft", "alan"], ["click", "#add"], ["click", "#reverse"], ["click", "#name-0"], ["click", "#reverse"],
    ["scroll", "#scroller", 40],
    # plain Html: a controlled input, a form, a select
    ["click", "#plain"],
    ["type", "#entry", "hello"], ["keydown", "#entry", "x"], ["keydown", "#entry", "shift+Y"],
    ["click", "#send"], ["type", "#entry", "again"], ["click", "#send"], ["click", "#send"],
    ["change", "#choice", "c"], ["change", "#choice", "a"],
    ["type", "#digits", "12"], ["type", "#digits", "12x"], ["type", "#digits", "12x3"], ["type", "#digits", "123"],
    ["mousedown", "#pad", [31, 47]], ["click", "#check"], ["click", "#check"], ["click", "#pick3"], ["change", "#choice", "b"],
    ["click", "#theme"], ["click", "#counter"], ["click", "#up"],
]

# What both pages start the program with.
FLAGS = json.dumps({"names": ["ada", "grace", "edsger"], "start": None, "dark": False, "level": 3, "page": {"footer": "sizes", "sizes": [1, 2, 3]}})

SHIM = "<script>window.requestAnimationFrame=function(f){return window.setTimeout(function(){f(performance.now());},16);};window.cancelAnimationFrame=window.clearTimeout;</script>"
PAGE = """<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>t</title>{shim}</head><body><div id="app"></div>
{program}
<script>{harness}</script>
<script>window.harnessPause = {pause}; runHarness({steps});</script>
</body></html>
"""


def build():
    WORK.mkdir(exist_ok=True)
    for arguments in (["--output=work/app.js"], ["--target=wasm-gc", "--output=work/app.wasm"]):
        done = subprocess.run([ALM, "make", "src/Main.elm"] + arguments, cwd=HERE, capture_output=True, text=True)
        if "Success" not in done.stdout:
            sys.exit(done.stdout + done.stderr)
    harness = (HERE / "harness.js").read_text()
    steps = json.dumps(STEPS[: int(os.environ.get("STEPS", len(STEPS)))])
    javascript = "<script>" + (WORK / "app.js").read_text() + "</script>\n<script>Elm.Main.init({ node: document.getElementById('app'), flags: " + FLAGS + " });</script>"
    module = base64.b64encode((WORK / "app.wasm").read_bytes()).decode()
    wasm = (
        "<script>" + (HERE / "host.js").read_text() + "</script>\n"
        "<script>AlmWasm.startSync(Uint8Array.from(atob('" + module + "'), function (c) { return c.charCodeAt(0); }), { node: document.getElementById('app'), flags: " + FLAGS + " });</script>"
    )
    for name, program in (("js", javascript), ("wasm", wasm)):
        (WORK / (name + ".html")).write_text(PAGE.format(shim=SHIM, program=program, harness=harness, steps=steps, pause=int(os.environ.get("PAUSE", 60))))


def results(name, address):
    """What the page at `address` left in its `pre` of results."""
    done = subprocess.run(
        [CHROME, "--headless=new", "--disable-gpu", "--window-size=1000,800", "--virtual-time-budget=30000", "--dump-dom", address],
        capture_output=True, text=True, timeout=45,
    )
    found = re.findall(r'<pre id="results">(.*?)</pre>', done.stdout, re.S)
    if not found:
        sys.exit(f"{name}: the page gave no results\n{done.stdout[-600:]}\n{done.stderr[-600:]}")
    return html.unescape(found[-1])


def run(name):
    return json.loads(results(name, "file://" + str(WORK / (name + ".html"))))


def wasm_page(source, module, harness, ports):
    """A page of the `tests/browser` program `source` on wasm-gc, started the
    way its harness starts the JavaScript one: `Elm.<module>.init`."""
    done = subprocess.run([ALM, "make", "src/" + source, "--target=wasm-gc", "--output=" + str(WORK / (module + ".wasm"))], cwd=HERE.parent, capture_output=True, text=True)
    if "Success" not in done.stdout:
        sys.exit(done.stdout + done.stderr)
    encoded = base64.b64encode((WORK / (module + ".wasm")).read_bytes()).decode()
    start = (
        "window.Elm = { " + module + ": { init: function (o) { return AlmWasm.startSync("
        "Uint8Array.from(atob('" + encoded + "'), function (c) { return c.charCodeAt(0); }), { node: o.node, ports: " + json.dumps(ports) + " }); } } };"
    )
    page = (
        '<!DOCTYPE html>\n<html><head><meta charset="utf-8"><title>t</title>' + SHIM + "</head><body>"
        "<script>" + (HERE / "host.js").read_text() + "</script><script>" + start + "</script>"
        "<script>" + (HERE.parent / harness).read_text() + "</script></body></html>"
    )
    (WORK / (module + ".html")).write_text(page)
    return WORK / (module + ".html")


class Pages(http.server.BaseHTTPRequestHandler):
    """Every address is the one page: the program is what reads the address."""

    def __init__(self, page, *arguments):
        self.page = page
        super().__init__(*arguments)

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(self.page)

    def log_message(self, *arguments):
        pass


def harnesses():
    """The last line of each harness: how many of its assertions held."""
    lines = {}
    element = wasm_page("Main.elm", "Main", "harness.js", ["toJs", "fromJs"])
    lines["Browser.element"] = results("Browser.element", "file://" + str(element))
    application = wasm_page("App.elm", "App", "harness-app.js", [])
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Pages, application.read_bytes()))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        lines["Browser.application"] = results("Browser.application", f"http://127.0.0.1:{server.server_address[1]}/")
    finally:
        server.shutdown()
    failed = False
    for name, text in lines.items():
        for line in text.splitlines():
            if line.startswith("FAIL"):
                print(f"{name}: {line}")
        total = text.strip().splitlines()[-1]
        print(f"{name} on wasm-gc: {total}")
        held = re.fullmatch(r"TOTAL (\d+)/(\d+)", total)
        failed = failed or not held or held.group(1) != held.group(2)
    return failed


def main():
    verbose = "-v" in sys.argv
    build()
    js, wasm = run("js"), run("wasm")
    for name, result in (("js", js), ("wasm", wasm)):
        for error in result["errors"]:
            print(f"{name}: {error}")
    different = 0
    for at, (a, b) in enumerate(zip(js["snapshots"], wasm["snapshots"])):
        if a == b:
            continue
        different += 1
        step = "at the start" if at == 0 else "after " + " ".join(str(part) for part in STEPS[at - 1])
        lines = [(x, y) for x, y in zip(a, b) if x != y]
        print(f"step {at} ({step}): {len(lines)} of {len(a)} lines differ" + ("" if len(a) == len(b) else f", and the page has {len(a)} lines in js, {len(b)} in wasm"))
        for x, y in lines if verbose else lines[:3]:
            print("    js   " + x.strip()[:260])
            print("    wasm " + y.strip()[:260])
    total = len(js["snapshots"])
    print(f"{total - different} of {total} pages the same" + ("" if not (js["errors"] or wasm["errors"]) else ", with errors"))
    failed = harnesses()
    sys.exit(1 if failed or different or js["errors"] or wasm["errors"] or len(wasm["snapshots"]) != total else 0)


if __name__ == "__main__":
    main()
