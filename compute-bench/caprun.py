"""Run a native binary under a memory cap and a deadline, passing its output on.

A miscompiled program can allocate without bound, so nothing the compiler
produced is run bare before it has been through here once. `ulimit -v` is not
enforced on macOS; RLIMIT_DATA is where it is honored, and the watchdog on
resident size holds where it is not.

    python3 -I caprun.py <binary> [args...]
"""
import os, resource, signal, subprocess, sys, time

CAP_MB = int(os.environ.get("CAP_MB", "2048"))
DEADLINE = float(os.environ.get("CAP_SECONDS", "30"))


def cap():
    try:
        hard = resource.getrlimit(resource.RLIMIT_DATA)[1]
        resource.setrlimit(resource.RLIMIT_DATA, (CAP_MB << 20, hard))
    except (ValueError, OSError):
        pass  # the watchdog below still holds


proc = subprocess.Popen(sys.argv[1:], preexec_fn=cap, start_new_session=True, stdin=subprocess.DEVNULL)
began, killed = time.time(), None
while proc.poll() is None:
    shown = subprocess.run(["ps", "-o", "rss=", "-p", str(proc.pid)], capture_output=True, text=True).stdout.strip()
    resident_mb = int(shown) / 1024 if shown.isdigit() else 0
    if resident_mb > CAP_MB:
        killed = f"over {CAP_MB} MB"
    elif time.time() - began > DEADLINE:
        killed = f"still running after {DEADLINE:.0f} s"
    if killed:
        os.killpg(proc.pid, signal.SIGKILL)
        break
    time.sleep(0.05)
proc.wait()
if killed:
    sys.exit(f"caprun: killed {sys.argv[1]}: {killed}")
sys.exit(proc.returncode if proc.returncode >= 0 else 128 - proc.returncode)
