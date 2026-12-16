# freefall-rs

A Rust port of the brain of [Freefall](https://github.com/walidboulanouar/freefall), the voice and screen computer-use agent by walidboulanouar and the Freefall contributors. Freefall is MIT licensed, and so is this port; the original copyright notice is kept in [LICENSE](LICENSE).

Freefall has two halves. The **app** (Swift on macOS, Rust on Windows and Linux) captures the screen and performs clicks and keystrokes. The **brain** (Python) plans: it sends the screen to a model, checks every action with a safety gate and tells the app what to do. This repository replaces the Python brain with one Rust binary, `freefall`. The apps are unchanged and talk to it over the same WebSocket protocol (`protocol/freefall-protocol.v1.json`).

Ported from upstream commit `b015caa` (2026-12-16).

## What it does and does not speed up

Measured on this machine, same scripted client for both brains, 30 runs each ([`bench/speed.py`](bench/speed.py), raw numbers in [`bench/results/`](bench/results/)):

| measure | Python brain (p50) | Rust brain (p50) |
|---|---:|---:|
| start until listening | 150.1 ms | 1.4 ms |
| brain's own time for a 3-action task (no model delay) | 12.1 ms | 1.5 ms |
| request to first action, no model delay | 2.5 ms | 0.9 ms |
| memory when idle | 35.2 MB | 3.4 MB |
| peak memory after 30 tasks | 42.3 MB | 6.8 MB |
| what you install | Python 3.11+ and ~69 MB of packages | one 6.4 MB file |
| **request to done, with a 1.2 s model and 0.4 s safety check** | **2181.6 ms** | **2177.9 ms** |

The last row is the honest one. With a real model, a voice click in Freefall takes about two seconds, and nearly all of it is the model, speech to text and the safety decision. The brain's own work was already a few milliseconds in Python. Rewriting it in Rust makes it start instantly, use a tenth of the memory and ship as one file, but **it does not make the agent noticeably faster at doing things**. Faster models, fewer model calls and smaller screenshots would.

Machine: x86_64 Linux VM, 4 CPUs, Python 3.13. The "model" and "safety check" are stand-ins with fixed delays (the same 1200 ms and 400 ms that upstream's `BENCHMARKS.md` uses). Requests are typed, not spoken, because speech to text is not ported yet.

## Does it behave the same?

- **Event by event:** [`bench/parity.py`](bench/parity.py) runs 17 scripted sessions against both brains and compares every event they send (ids and timings normalized). All 17 are identical, including confirmations approved and declined, quit and delete shortcuts that always ask, held keys, drags, repeated actions on a frozen screen, stopping mid-task, guide mode, instant commands and protocol errors.
- **Upstream's client tests:** the 6 end-to-end tests in `clients/core/tests/brain_e2e.rs` pass against the Rust brain.
- **Safety gate:** the same rules as upstream (the gate crate in `clients/brain/gate` is upstream's own Rust gate). Sends, deletes, payments and password fields still ask; Esc twice still stops; the scripted demo model still runs in dry run only.

```sh
cd brain && cargo build --release
python bench/parity.py --python /path/to/venv/bin/python --upstream /path/to/freefall --rust brain/target/release/freefall
cd clients && FREEFALL_PYTHON=$PWD/../scripts/fake-brain-as-python cargo test -p freefall-client-core --test brain_e2e
```

## Not tested

- **The Mac app and a real screen.** Everything above ran in a Linux VM with a simulated app. Nobody has driven a real Mac with this brain yet.
- **Real models.** The OpenAI-compatible (OpenAI, OpenRouter, DeepSeek, Vercel, Ollama, LM Studio), Anthropic API and Gemini API clients are written but were not run against the live services.

## Use it

```sh
cd brain && cargo build --release
./target/release/freefall serve --provider openrouter:<model>      # listens on ws://127.0.0.1:8765/v1/session
```

The Freefall Mac app connects to a brain that is already listening on its brain address (default `ws://127.0.0.1:8765/v1/session`) instead of starting its own, so start `freefall serve` first, then open the app.

MCP (for Claude Code and other MCP clients), driving the app's session through the running brain:

```sh
claude mcp add freefall -- /path/to/freefall mcp
```

Keys come from the same environment variables as upstream (`OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, ...). Local models need no key.

## What is not ported yet

The port covers the planner loop, safety gate, confirmations, tasks, modes (dry run, background, guide), drawing, instant commands, the MCP server and the WebSocket and control-socket servers. These upstream features are missing:

- Speech to text and push-to-talk (the brain says so and typed requests still work), Live mode, voice answers inserted into fields
- The ChatGPT/Codex CLI planner, remote safety deciders (a local decider stands in), Gemini thinking settings, the OpenAI Responses API
- Routines and recordings, app notes, the pointer lane, mid-task replanning and early done
- Run logs and telemetry files, the TOML config file (`--config` is accepted and ignored with a note), MCP over HTTP and MCP's local-capture fallback, the local `run` command
- On Windows, the MCP control channel (it uses a Unix socket)
- Secret redaction in logs is simpler than upstream's

The Rust brain is about 8,500 lines against upstream's 24,000 lines of Python, mostly because of this list.

## Layout

- `brain/` the Rust brain (`freefall` binary)
- `clients/` upstream's Rust clients for Windows and Linux and the gate crate, unchanged except the gate's close-shortcut rule
- `protocol/` the wire protocol schema
- `bench/` parity and speed harnesses
