#!/usr/bin/env python3
"""Does every project the compile benchmark measures still build, on every target?

The benchmark records a project a compiler cannot build as a blank, which is
right for a table of timings and no way to find out: exosphere did not build
for wasm-gc for two days (a `case` on a list pattern of 32 names took more
locals than were reserved) and nothing said so, because the test suite compiles
small programs and the benchmark was not run.

This builds each project once for each of alm's targets, without the build
cache, and looks at what came out: node has to take the JavaScript's syntax,
the engine has to validate the wasm, and the native binary has to be there. A
build that fails and is not in `EXPECTED` is an error, and so is one that is in
it and builds (the list is then out of date).

    python3 compile-bench/check.py [part of a project's name ...]

The package projects are a `main` that imports the package and uses none of it.
JavaScript is built with `ALM_KEEP_UNREACHED=1` for them, so that all of the
package is emitted; wasm-gc and native code compile what `main` reaches, which
for those is next to nothing, and it is the applications that test them.

Every build runs under `compute-bench/caprun.py`: a memory cap and a deadline,
since a compiler that is wrong can also be one that does not stop.
"""

import os
import pathlib
import subprocess
import sys
import tempfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import run  # noqa: E402
import workloads  # noqa: E402

REPO = run.REPO
ALM = run.ALM
CAPRUN = REPO / "compute-bench" / "caprun.py"
CAP = {"CAP_MB": "3072", "CAP_SECONDS": "120"}

# (project, target) -> why it does not build. Nothing else may fail.
EXPECTED = {
    ("exosphere/exosphere", "native"): "a browser application: its ports and the DOM have nothing to link with",
}

def fullest_cache():
    """The package cache to stage the projects from: of the releases alm reads
    (`CACHE_VERSIONS` in `packages.rs`), the one that holds the most.

    The benchmark follows the `elm` on the PATH, since elm reads only its own
    release's cache; alm reads them all, and on a machine where elm was
    upgraded the newest holds little.
    """
    home = pathlib.Path.home() / ".elm"
    held = lambda version: sum(1 for _ in (home / version / "packages").glob("*/*"))
    return max(["0.19.3", "0.19.2", "0.19.1"], key=held)


VALIDATE_WASM = "new WebAssembly.Module(require('fs').readFileSync(process.argv[1]))"


def targets(application):
    """(target, extra environment, arguments, output suffix, how to check it)."""
    whole = {} if application else {"ALM_KEEP_UNREACHED": "1"}
    return [
        ("js", whole, [], ".js", lambda out: ["node", "--check", str(out)]),
        ("wasm-gc", {}, ["--target=wasm-gc"], ".wasm",
         lambda out: ["node", "-e", VALIDATE_WASM, str(out)]),
        ("native", {}, ["--target=native"], ".bin", None),
    ]


def last_line(text):
    lines = [line for line in text.strip().splitlines() if line.strip()]
    return lines[-1][:160] if lines else "no output"


def build(directory, entry, target, env, args, out, check):
    """None if it built and what came out is sound, else what went wrong."""
    out.unlink(missing_ok=True)
    command = [sys.executable, "-I", str(CAPRUN), str(ALM), "make", entry, *args, f"--output={out}"]
    done = subprocess.run(command, cwd=directory, capture_output=True, text=True,
                          env={**os.environ, **CAP, "ALM_NO_CACHE": "1", **env})
    if done.returncode != 0:
        return last_line(done.stderr or done.stdout)
    if not out.is_file() or out.stat().st_size == 0:
        return "the compiler said it built, and wrote nothing"
    if check is not None:
        checked = subprocess.run(check(out), capture_output=True, text=True)
        if checked.returncode != 0:
            return f"built, but not sound: {last_line(checked.stderr)}"
    return None


def main():
    if not ALM.is_file():
        sys.exit(f"No alm binary at {ALM}.\n    cargo build --release -p alm")
    wanted = [part.lower() for part in sys.argv[1:]]
    chosen = lambda name: not wanted or any(part in name.lower() for part in wanted)

    workloads.ELM_VERSION = fullest_cache()
    workloads.PACKAGES = pathlib.Path.home() / ".elm" / workloads.ELM_VERSION / "packages"

    wrong = []
    with tempfile.TemporaryDirectory(dir=REPO / ".almtmp") as scratch:
        scratch = pathlib.Path(scratch)
        projects = []
        for package in run.LIBRARIES:
            if not chosen(package):
                continue
            made = workloads.wrap(package, scratch / "workloads")
            if made is None:
                print(f"  {package:32s} skipped: not resolvable from ~/.elm")
                continue
            projects.append((package, made[0], made[1], False))
        for app in run.APPLICATIONS:
            if not chosen(app["name"]):
                continue
            staged = run.stage(app, scratch)
            if staged is not None:
                projects.append((*staged, True))

        for name, directory, entry, application in projects:
            cells = []
            for target, env, args, suffix, check in targets(application):
                out = scratch / f"out{suffix}"
                failure = build(directory, entry, target, env, args, out, check)
                reason = EXPECTED.get((name, target))
                if failure is None and reason is None:
                    cells.append(f"{target} ok ({out.stat().st_size // 1024} KB)")
                elif failure is not None and reason is not None:
                    cells.append(f"{target} not built, as expected ({reason})")
                elif failure is not None:
                    cells.append(f"{target} FAILED")
                    wrong.append(f"{name}, {target}: {failure}")
                else:
                    cells.append(f"{target} BUILT")
                    wrong.append(f"{name}, {target}: builds, and EXPECTED says it does not ({reason})")
            print(f"  {name:32s} " + "; ".join(cells))

    if wrong:
        print("\n" + "\n".join(wrong))
        sys.exit(1)
    print("\nevery project builds on every target it is expected to")


if __name__ == "__main__":
    main()
