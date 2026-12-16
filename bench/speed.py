"""Measure the Python brain and the Rust brain the same way, on this machine.

    python bench/speed.py --python /path/to/python --upstream /path/to/freefall \
        --rust brain/target/release/freefall [--runs 30] [--json out.json]

What it measures, for each brain:

  startup      process start until it prints the port it listens on (both
               load the same fake planner; Python also imports its packages)
  memory       resident memory once idle, and the peak after all task runs
  overhead     one task of 3 actions with no model or decider delay: typed
               request -> first action acknowledged, and -> task done. This is
               the brain's own time (gate, dispatch, waits on the client).
  realistic    the same task with stated stand-in delays: model 1200 ms to
               first token, safety decision 400 ms, the app acknowledges in
               20 ms and sends a new frame 150 ms after each action (the
               delays upstream's BENCHMARKS.md uses for its simulated app)

No real model, screen or network. Speech to text is left out because the Rust
brain does not have it yet; requests are typed. Needs websockets and Pillow.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import platform
import statistics
import struct
import subprocess
import sys
import tempfile
import time

import websockets

sys.path.insert(0, os.path.dirname(__file__))
from parity import FRAMES, base_create  # noqa: E402

SCRIPT = 'click 300 200\nscroll 0 300\nclick 400 300\ndone "finished"\n'


def pct(xs, p):
    xs = sorted(xs)
    if not xs:
        return None
    k = (len(xs) - 1) * p / 100
    lo, hi = int(k), min(int(k) + 1, len(xs) - 1)
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def spawn(cmd, tmp, env_extra):
    env = dict(os.environ)
    env.update(env_extra)
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd + ["--data-dir", tmp, "--provider", "fake:bench"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    line = proc.stdout.readline().decode()
    started = time.perf_counter() - t0
    return proc, int(line.split()[1]), started


def stop(proc):
    proc.stdin.close()
    try:
        proc.wait(5)
    except subprocess.TimeoutExpired:
        proc.kill()


def mem_kb(pid, field):
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith(field + ":"):
                return int(line.split()[1])
    return None


async def tasks(port, runs, ack_ms, frame_ms):
    """One session, `runs` tasks in a row. Returns per-task (first action, done) in ms."""
    out = []
    seq = 0
    async with websockets.connect(f"ws://127.0.0.1:{port}/v1/session", max_size=8 << 20) as ws:

        async def frame():
            nonlocal seq
            seq += 1
            await ws.send(struct.pack(">BdI", 1, time.monotonic(), seq) + FRAMES[seq % len(FRAMES)])

        await ws.send(json.dumps({"type": "session.create", "data": base_create("background", target="Notes")}))
        await frame()
        state = {"t0": 0.0, "first": None, "done": None}
        done_ev = asyncio.Event()

        async def reply(cmds):
            if ack_ms:
                await asyncio.sleep(ack_ms / 1000)
            results = [{"cmd_id": c["cmd_id"], "ok": True, "at": time.monotonic()} for c in cmds]
            await ws.send(json.dumps({"type": "computer.command.results", "data": {"results": results}}))
            if state["first"] is None and any(not c["line"].startswith(("done", "say")) for c in cmds):
                state["first"] = (time.perf_counter() - state["t0"]) * 1000
            if frame_ms:
                await asyncio.sleep(frame_ms / 1000)
            await frame()

        async def reader():
            async for raw in ws:
                if isinstance(raw, bytes):
                    continue
                ev = json.loads(raw)
                t, d = ev["type"], ev.get("data", {})
                if t == "computer.commands":
                    asyncio.create_task(reply(d["cmds"]))
                elif t == "confirm.request":
                    await ws.send(json.dumps({"type": "confirm.reply", "data": {"confirm_id": d["confirm_id"], "approved": True}}))
                elif t == "task.updated" and d.get("state") in ("done", "stopped", "failed"):
                    state["done"] = (time.perf_counter() - state["t0"]) * 1000
                    state["final"] = d.get("state")
                    done_ev.set()

        rt = asyncio.create_task(reader())
        await asyncio.sleep(0.3)
        for _ in range(runs):
            state.update(first=None, done=None)
            done_ev.clear()
            state["t0"] = time.perf_counter()
            await ws.send(json.dumps({"type": "input.text.append", "data": {"text": "click the two buttons"}}))
            await asyncio.wait_for(done_ev.wait(), 60)
            if state.get("final") != "done":
                raise RuntimeError(f"task ended {state.get('final')}")
            out.append((state["first"], state["done"]))
            await asyncio.sleep(0.3)  # let the session go idle between tasks
        rt.cancel()
    return out


def measure(name, cmd, runs):
    res = {"brain": name}
    with tempfile.TemporaryDirectory() as tmp:
        script = os.path.join(tmp, "script.txt")
        with open(script, "w") as f:
            f.write(SCRIPT)
        # startup
        starts = []
        for _ in range(runs):
            with tempfile.TemporaryDirectory() as d:
                p, _, s = spawn(cmd, d, {"FREEFALL_FAKE_SCRIPT_FILE": script})
                starts.append(s * 1000)
                stop(p)
        res["startup_ms"] = starts

        # overhead: no delays
        p, port, _ = spawn(cmd, tmp, {"FREEFALL_FAKE_SCRIPT_FILE": script})
        time.sleep(0.3)
        res["idle_rss_kb"] = mem_kb(p.pid, "VmRSS")
        r = asyncio.run(tasks(port, runs, 0, 0))
        res["overhead_first_ms"] = [a for a, _ in r]
        res["overhead_done_ms"] = [b for _, b in r]
        res["peak_rss_kb"] = mem_kb(p.pid, "VmHWM")
        stop(p)

        # realistic: stated stand-in delays
        env = {"FREEFALL_FAKE_SCRIPT_FILE": script, "FREEFALL_FAKE_TTFT_MS": "1200", "FREEFALL_FAKE_DECIDE_MS": "400"}
        p, port, _ = spawn(cmd, tmp, env)
        r = asyncio.run(tasks(port, max(5, runs // 3), 20, 150))
        res["real_first_ms"] = [a for a, _ in r]
        res["real_done_ms"] = [b for _, b in r]
        stop(p)
    return res


def row(label, xs, unit="ms"):
    return f"| {label} | {statistics.median(xs):.1f} | {pct(xs, 95):.1f} |"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--python", required=True)
    ap.add_argument("--upstream", required=True)
    ap.add_argument("--rust", required=True)
    ap.add_argument("--runs", type=int, default=30)
    ap.add_argument("--json")
    a = ap.parse_args()
    py = measure("python", [a.python, os.path.join(a.upstream, "clients/scripts/fake_brain.py")], a.runs)
    rs = measure("rust", [a.rust, "fake-brain"], a.runs)
    info = {
        "machine": f"{platform.processor() or platform.machine()}, {os.cpu_count()} CPUs, {platform.system()} {platform.release()}",
        "python": subprocess.run([a.python, "-V"], capture_output=True, text=True).stdout.strip(),
        "runs": a.runs,
        "date": time.strftime("%Y-%m-%d"),
    }
    print(json.dumps(info))
    print("| measure | Python p50 | Python p95 | Rust p50 | Rust p95 |")
    print("|---|---:|---:|---:|---:|")
    for key, label in [
        ("startup_ms", "startup to listening (ms)"),
        ("overhead_first_ms", "no delays: request to first action (ms)"),
        ("overhead_done_ms", "no delays: request to done (ms)"),
        ("real_first_ms", "stand-in delays: request to first action (ms)"),
        ("real_done_ms", "stand-in delays: request to done (ms)"),
    ]:
        p, r = py[key], rs[key]
        print(f"| {label} | {statistics.median(p):.1f} | {pct(p, 95):.1f} | {statistics.median(r):.1f} | {pct(r, 95):.1f} |")
    for key, label in [("idle_rss_kb", "memory when idle (MB)"), ("peak_rss_kb", "peak memory after the runs (MB)")]:
        print(f"| {label} | {py[key] / 1024:.1f} | | {rs[key] / 1024:.1f} | |")
    if a.json:
        with open(a.json, "w") as f:
            json.dump({"info": info, "python": py, "rust": rs}, f, indent=1)


if __name__ == "__main__":
    main()
