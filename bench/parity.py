"""Drive the Python brain and the Rust brain with the same scripted client and
compare what each sends back, event by event.

    python bench/parity.py --python /path/to/python --upstream /path/to/freefall \
        --rust brain/target/release/freefall

Each scenario starts a fresh brain (`fake_brain.py` for Python, `freefall
fake-brain` for Rust) with the same environment, connects one simulated app
over the v1 WebSocket protocol, sends the same frames and events, and records
every event the brain sends. Ids, timestamps and timings are normalized away;
everything else must match. Needs Python 3.11+ with `websockets` and `Pillow`.
"""

from __future__ import annotations

import argparse
import asyncio
import io
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field

import websockets
from PIL import Image, ImageDraw

W, H = 1280, 800


def jpeg(n: int) -> bytes:
    img = Image.new("RGB", (W, H), (30 + n * 17 % 200, 60, 90))
    d = ImageDraw.Draw(img)
    d.rectangle([100 + n * 5, 100, 400 + n * 5, 300], fill=(240, 240, 240))
    buf = io.BytesIO()
    img.save(buf, "JPEG", quality=80)
    return buf.getvalue()


FRAMES = [jpeg(i) for i in range(64)]


FIXTURE_AX = [
    {"role": "AXStaticText", "value": "Fixture", "x": 907, "y": 526, "w": 54, "h": 20},
    {"role": "AXTextField", "placeholder": "Search", "id": "search-field", "x": 907, "y": 558, "w": 259, "h": 20},
    {"role": "AXButton", "label": "Search", "id": "search-button", "x": 1172, "y": 558, "w": 57, "h": 20},
    {"role": "AXStaticText", "id": "result-label", "value": "Results for Jev", "x": 907, "y": 590, "w": 120, "h": 15},
] + [
    {"role": "AXButton", "title": f"Jev result {i}", "id": f"result-{i}", "x": 907, "y": 592 + 20 * i, "w": 90, "h": 16}
    for i in (1, 2, 3)
]


@dataclass
class Scenario:
    name: str
    create: dict
    steps: list  # ("text", str) | ("event", type, data) | ("sleep", s) | ("audio", seconds, loud)
    env: dict = field(default_factory=dict)
    script: list[str] | None = None
    provider: str = "fake:demo"
    confirm: bool | None = True  # reply to confirm.request; None = never reply
    settle: float = 3.0  # seconds to wait for the brain to go quiet
    still: bool = False  # the screen never changes after an action
    ax: list | None = None  # elements to answer ax.query with
    loose_frames: bool = False  # which frame a line used depends on when frames land


def base_create(mode="dry-run", target=None, **kw):
    d = {
        "client": "parity/1",
        "mode": mode,
        "modes": ["dry-run", "background", "guide"],
        "displays": [{"id": 1, "frame": {"x": 0, "y": 0, "width": W, "height": H}, "scale": 1.0}],
        "capabilities": ["draw"],
        "platform": "macos",
    }
    if target:
        d["target_app"] = target
        d["capture"] = "app"
    d.update(kw)
    return d


SCENARIOS = [
    Scenario("demo dry run", base_create(), [("text", "show me a dry run")]),
    Scenario(
        "background actions on a target app",
        base_create("background", target="Notes"),
        [("text", "write a note that says hello")],
        script=[
            'click 300 200\ntype "hello from the parity test"\npress cmd+a\nscroll 0 300\nwait 100\n'
            'not a command line\ndone "typed the note"\n'
        ],
    ),
    Scenario(
        "send asks first, user approves",
        base_create("background", target="Mail"),
        [("text", "reply to the email")],
        script=['type "thanks, see you then"\npress cmd+return\ndone "sent the reply"\n'],
        env={"FREEFALL_FAKE_ANSWERS": json.dumps({"risk": 4})},
        confirm=True,
    ),
    Scenario(
        "send asks first, user declines",
        base_create("background", target="Mail"),
        [("text", "reply to the email")],
        script=['type "thanks, see you then"\npress cmd+return\ndone "sent the reply"\n'],
        env={"FREEFALL_FAKE_ANSWERS": json.dumps({"risk": 4})},
        confirm=False,
    ),
    Scenario(
        "same actions repeat until stuck",
        base_create("background", target="Notes"),
        [("text", "keep clicking")],
        script=["click 300 200\n"],
        settle=6.0,
    ),
    Scenario(
        "same click on a screen that never changes",
        base_create("background", target="Notes"),
        [("text", "keep clicking")],
        script=["click 300 200\n"],
        still=True,
        settle=8.0,
    ),
    Scenario(
        "guide mode explains and never acts",
        base_create("guide"),
        [("text", "where is the save button")],
        script=['box 100 100 300 200 "Save is here" @save\nsay "Click Save at the top."\ndone "showed the save button"\n'],
    ),
    Scenario(
        "instant scroll",
        base_create("background", target="Safari"),
        [("text", "scroll down")],
    ),
    Scenario(
        "protocol errors",
        base_create(),
        [
            ("event", "no.such.event", {}),
            ("event", "memory.set", {"text": "x" * 2001}),
            ("event", "task.dismiss", {"task_id": 99}),
            ("event", "client.state", {"held": "cmd"}),
            ("event", "draw.event", {"kind": "cleared", "by": "robot"}),
            ("event", "input.text.append", {"text": "   "}),
            ("event", "input.text.append", {"text": "hi", "replay": "yes"}),
        ],
    ),
    Scenario(
        "scripted model refused outside dry run",
        base_create("background"),
        [("text", "open safari")],
    ),
    Scenario(
        "missing key",
        base_create(),
        [("text", "open safari")],
        provider="openai:gpt-5",
        env={"OPENAI_API_KEY": ""},
    ),
    Scenario(
        "quit shortcut always asks",
        base_create("background", target="Notes"),
        [("text", "quit notes")],
        script=['press cmd+q\ndone "quit"\n'],
        confirm=False,
    ),
    Scenario(
        "held key turns a press into a delete",
        base_create("background", target="Finder"),
        [("text", "delete the file")],
        script=['hold cmd\npress delete\nrelease cmd\ndone "deleted"\n'],
        confirm=True,
    ),
    Scenario(
        "drag with the mouse held",
        base_create("background", target="Finder"),
        [("text", "drag the file")],
        script=['move 100 100\nhold mouse\nmove 400 300\nrelease mouse\ndone "dragged"\n'],
    ),
    Scenario(
        "hold mouse without a move first",
        base_create("background", target="Finder"),
        [("text", "drag the file")],
        script=['hold mouse\nrelease mouse\ndone "dragged"\n'],
    ),
    Scenario(
        "say and ask stops the turn",
        base_create("background", target="Notes"),
        [("text", "help me")],
        script=['say "Which note do you mean?"\n'],
    ),
    Scenario(
        "stop in the middle",
        base_create("background", target="Notes"),
        [("text", "type a long note"), ("sleep", 0.6), ("event", "computer.input.nack", {"reason": "user", "scope": "task"})],
        script=['type "one"\nwait 2000\ntype "two"\ndone "typed"\n'],
        env={"FREEFALL_FAKE_CHUNK_MS": "20"},
    ),
    # Push to talk. Both fake brains transcribe with the fake recognizer
    # ("fake:search"), so speech becomes the task "search".
    Scenario(
        "push to talk starts a task",
        base_create("background", target="Notes"),
        [("audio", 1.0, True), ("event", "input.audio.end", {})],
        script=['type "hello"\ndone "searched"\n'],
    ),
    Scenario(
        "push to talk with only silence",
        base_create("background", target="Notes"),
        [("audio", 1.0, False), ("event", "input.audio.end", {})],
        settle=1.0,
    ),
    Scenario(
        "push to talk tap without audio",
        base_create("background", target="Notes"),
        [("event", "input.audio.end", {})],
        settle=1.0,
    ),
    # Live mode with the scripted live model (fake:fixture): two spoken turns;
    # targets are found in the accessibility table, then act and check run.
    Scenario(
        "live mode with the fake fixture",
        base_create("background", target="Fixture", capabilities=["draw", "ax.query"]),
        [
            ("event", "live.start", {"provider": "fake:fixture"}),
            ("audio", 0.8, True),
            ("audio", 0.6, False),
            ("sleep", 1.5),
            ("audio", 0.8, True),
            ("audio", 0.6, False),
            ("sleep", 2.5),
            ("event", "live.stop", {}),
        ],
        ax=FIXTURE_AX,
        settle=2.0,
        loose_frames=True,
    ),
]


def pcm(seconds: float, loud: bool) -> bytes:
    n = int(24000 * seconds)
    if not loud:
        return bytes(2 * n)
    return b"".join(struct.pack("<h", ((i % 48) - 24) * 500) for i in range(n))


def normalize(ev: dict, names: dict) -> dict:
    """Drop ids, clocks and timings; number cmd/confirm ids in order seen."""
    data = json.loads(json.dumps(ev.get("data", {})))

    def name(v):
        if v not in names:
            names[v] = f"<id{len(names)}>"
        return names[v]

    def walk(o, key=""):
        if isinstance(o, dict):
            out = {}
            for k, v in o.items():
                if k in ("ts", "decision_ms", "latency_ms", "at", "t", "clocks", "session", "elapsed_ms"):
                    continue
                if k.endswith("_t") or k.endswith("_ms"):
                    continue
                if k in ("cmd_id", "confirm_id", "key", "query_id") and isinstance(v, str):
                    out[k] = name(v)
                    continue
                out[k] = walk(v, k)
            return out
        if isinstance(o, list):
            return [walk(x, key) for x in o]
        if isinstance(o, float):
            return round(o, 3)
        if isinstance(o, str):
            o = re.sub(r"\bs_[0-9a-f]{32}\b", "<session>", o)
            o = re.sub(r"\bc_\d{12}\b", "<cmd>", o)
            return o
        return o

    out = walk(data)
    if ev["type"] == "clock.report":
        # Clock values are timings; compare only which clocks are present.
        out = {k: (v if k == "cmd_id" or v is None else "<ms>") for k, v in out.items()}
    return {"type": ev["type"], "data": out}


async def run_one(cmd: list[str], sc: Scenario, tmp: str) -> tuple[list[dict], float]:
    env = dict(os.environ)
    env.update(sc.env)
    if sc.script is not None:
        path = os.path.join(tmp, "script.txt")
        with open(path, "w") as f:
            f.write("\n---\n".join(s.rstrip("\n") for s in sc.script) + "\n")
        env["FREEFALL_FAKE_SCRIPT_FILE"] = path
        provider = "fake:bench"  # fake:demo ignores the script file
    else:
        provider = sc.provider
    proc = subprocess.Popen(
        cmd + ["--data-dir", tmp, "--provider", provider],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    line = proc.stdout.readline().decode()
    port = int(line.split()[1])
    events: list[dict] = []
    names: dict = {}
    seq = 0

    async def frame(ws):
        nonlocal seq
        seq += 1
        img = FRAMES[0] if sc.still else FRAMES[seq % len(FRAMES)]
        await ws.send(struct.pack(">BdI", 1, time.monotonic(), seq) + img)

    t0 = time.perf_counter()
    try:
        async with websockets.connect(f"ws://127.0.0.1:{port}/v1/session", max_size=8 << 20) as ws:
            await ws.send(json.dumps({"type": "session.create", "data": sc.create}))
            await frame(ws)

            async def reader():
                async for raw in ws:
                    if isinstance(raw, bytes):
                        continue
                    ev = json.loads(raw)
                    events.append(normalize(ev, names))
                    t, d = ev["type"], ev.get("data", {})
                    if t == "computer.commands":
                        results = [{"cmd_id": c["cmd_id"], "ok": True, "at": time.monotonic()} for c in d["cmds"]]
                        await ws.send(json.dumps({"type": "computer.command.results", "data": {"results": results}}))
                        await frame(ws)
                    elif t == "ax.query" and sc.ax is not None:
                        await ws.send(json.dumps({"type": "ax.result", "data": {"query_id": d["query_id"], "elements": sc.ax}}))
                    elif t == "confirm.request" and sc.confirm is not None:
                        await ws.send(
                            json.dumps({"type": "confirm.reply", "data": {"confirm_id": d["confirm_id"], "approved": sc.confirm}})
                        )

            rt = asyncio.create_task(reader())
            for step in sc.steps:
                if step[0] == "text":
                    await ws.send(json.dumps({"type": "input.text.append", "data": {"text": step[1]}}))
                elif step[0] == "event":
                    await ws.send(json.dumps({"type": step[1], "data": step[2]}))
                elif step[0] == "sleep":
                    await asyncio.sleep(step[1])
                elif step[0] == "audio":
                    data = pcm(step[1], step[2])
                    for i in range(0, len(data), 4800):  # 100 ms chunks, like the app
                        await ws.send(struct.pack(">BdI", 2, time.monotonic(), i // 4800) + data[i : i + 4800])
            # Wait until the brain has been quiet for a while (or the settle limit).
            last, quiet = -1, 0
            deadline = time.monotonic() + sc.settle + 20
            await asyncio.sleep(0.5)
            while time.monotonic() < deadline:
                await asyncio.sleep(0.25)
                labels = [e["data"].get("label") for e in events if e["type"] == "computer.label.updated"]
                idle = bool(labels) and labels[-1] in ("Listening", "Paused")
                quiet = quiet + 1 if len(events) == last else 0
                last = len(events)
                if idle and quiet >= 6:  # idle and nothing new for 1.5 s
                    break
            elapsed = time.perf_counter() - t0
            rt.cancel()
    finally:
        proc.stdin.close()
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()
    return events, elapsed


def comparable(events: list[dict], loose_frames: bool = False) -> list[dict]:
    """Drop clock re-reports. A command's clocks are re-sent when its app
    response or feedback time lands; how many re-sends happen depends on
    thread timing (it varies run to run on the Python brain too)."""
    seen, out = set(), []
    for e in events:
        if e["type"] == "clock.report":
            cid = e["data"].get("cmd_id")
            if cid in seen:
                continue
            seen.add(cid)
        if loose_frames:
            e = json.loads(json.dumps(e))
            for c in e["data"].get("cmds", []):
                c.pop("seq", None)
                c.pop("frame_seq", None)
            e["data"].pop("frame_seq", None)
        out.append(e)
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--python", required=True)
    ap.add_argument("--upstream", required=True, help="checkout of walidboulanouar/freefall")
    ap.add_argument("--rust", required=True)
    ap.add_argument("--only")
    ap.add_argument("-v", action="store_true")
    a = ap.parse_args()
    py_cmd = [a.python, os.path.join(a.upstream, "clients/scripts/fake_brain.py")]
    rs_cmd = [a.rust, "fake-brain"]
    failed = 0
    for sc in SCENARIOS:
        if a.only and a.only not in sc.name:
            continue
        with tempfile.TemporaryDirectory() as t1, tempfile.TemporaryDirectory() as t2:
            py, _ = asyncio.run(run_one(py_cmd, sc, t1))
            rs, _ = asyncio.run(run_one(rs_cmd, sc, t2))
        py, rs = comparable(py, sc.loose_frames), comparable(rs, sc.loose_frames)
        same = py == rs
        failed += not same
        print(f"{'same' if same else 'DIFF'}  {sc.name}  ({len(py)} events from Python, {len(rs)} from Rust)")
        if not same or a.v:
            for i in range(max(len(py), len(rs))):
                p = py[i] if i < len(py) else None
                r = rs[i] if i < len(rs) else None
                mark = "  " if p == r else "!!"
                if p != r or a.v:
                    print(f"  {mark} {i:2d} py: {json.dumps(p)[:300]}")
                    if p != r:
                        print(f"        rs: {json.dumps(r)[:300]}")
    print(f"{len(SCENARIOS) - failed if not a.only else '-'} scenarios identical, {failed} differ")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
