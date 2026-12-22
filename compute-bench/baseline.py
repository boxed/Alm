#!/usr/bin/env python3
"""baseline.py [size]: mandelbrot in Rust (baseline/mandelbrot.rs, `rustc -O`) beside alm's native code.

Each is a process, timed whole, the fastest of a number of runs taken turn
about, less what a process of its kind takes to do nothing. The size is 400,
which is what `./build.sh` built; for another, alm's is compiled here from
src/Mandelbrot.elm with `bench` given that size.
"""
import pathlib, re, subprocess, sys, time

here = pathlib.Path(__file__).resolve().parent
build = here / "build"
size = int(sys.argv[1]) if len(sys.argv) > 1 else 400
runs = 40 if size <= 600 else 9

rust = build / "mandelbrot-rust"
subprocess.run(["rustc", "--edition", "2021", "-C", "opt-level=3", "-o", str(rust), str(here / "baseline" / "mandelbrot.rs")], check=True)

alm = build / "Mandelbrot.native"
if size != 400:
    # A copy of the workload with the other size, under build/.
    scratch = build / "baseline" / "src"
    scratch.mkdir(parents=True, exist_ok=True)
    source = (here / "src" / "Mandelbrot.elm").read_text()
    sized, count = re.subn(r"bench 400\b", f"bench {size}", source)
    assert count == 1, "src/Mandelbrot.elm no longer ends in `bench 400`"
    (scratch / "Mandelbrot.elm").write_text(sized)
    (scratch.parent / "elm.json").write_text((here / "elm.json").read_text())
    alm = build / "baseline" / f"Mandelbrot{size}.native"
    subprocess.run(
        [str(here.parent / "target" / "release" / "alm"), "make", "src/Mandelbrot.elm", "--target=native", f"--output={alm}"],
        cwd=scratch.parent, check=True, stdout=subprocess.DEVNULL,
    )

programs = {
    "rust, nothing": [str(rust)],
    "alm, nothing": [str(build / "Noop.native")],
    "rust, as the Elm is written": [str(rust), str(size)],
    "rust, zi first": [str(rust), str(size), "zi-first"],
    "alm native": [str(alm)],
}
best = {name: float("inf") for name in programs}
answers = {}
for _ in range(runs):
    for name, command in programs.items():
        started = time.perf_counter()
        done = subprocess.run(command, capture_output=True, text=True, timeout=60)
        best[name] = min(best[name], (time.perf_counter() - started) * 1000)
        answers[name] = done.stdout.strip()
counted = {answers[name] for name in programs if "nothing" not in name}
assert len(counted) == 1, f"they disagree: {answers}"

print(f"mandelbrot {size}²: {counted.pop()} points inside (ms, fastest of {runs} runs, less starting up)")
for name in programs:
    if "nothing" in name:
        continue
    floor = best["rust, nothing" if name.startswith("rust") else "alm, nothing"]
    print(f"  {name:30}{best[name] - floor:8.2f}")
print(f"  starting up: rust {best['rust, nothing']:.2f}, alm {best['alm, nothing']:.2f}")
