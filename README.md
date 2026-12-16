# freefall-rs

A Rust port of the brain of [Freefall](https://github.com/walidboulanouar/freefall), the voice and screen computer-use agent by walidboulanouar and the Freefall contributors. Freefall is MIT licensed, and so is this port; the original copyright notice is kept in [LICENSE](LICENSE).

Freefall has two halves. The **app** (Swift on macOS, Rust on Windows and Linux) captures the screen and performs clicks and keystrokes. The **brain** (Python) plans: it sends the screen to a model, checks every action with a safety gate and tells the app what to do. This repository replaces the Python brain with one Rust binary, `freefall`. The apps talk to it over the same WebSocket protocol (`protocol/freefall-protocol.v1.json`). The Windows and Linux apps are unchanged; the Mac app is included in `app/` with smoother motion (see [The Mac app](#the-mac-app)).

Ported from upstream commit `b015caa` (2026-12-16).

## Install on a Mac (Apple silicon)

```sh
curl -fsSL https://raw.githubusercontent.com/luffyxak/freefall-rs/main/install.sh | sh
```

The script downloads the latest release, checks its SHA-256 and puts `freefall` in `~/.local/bin`. Read it first if you like: [`install.sh`](install.sh). You also need the Freefall Mac app from [upstream](https://github.com/walidboulanouar/freefall).

Then:

```sh
freefall
```

The first time, it asks three things and saves them: which model plans the clicks (and its API key), how push to talk turns speech into text, and whether to ask before risky actions. After that, `freefall` just starts the brain. Open the Freefall app and it connects by itself. Run `freefall setup` any time to change the answers.

In a terminal, setup is a short animated flow: arrow keys to pick, a hidden key field, a live download bar for the speech model and a summary card at the end. Piped or scripted, it falls back to plain numbered questions. `NO_COLOR=1` drops the colors and `FREEFALL_NO_ANIMATION=1` drops the motion. `cargo run --release --example look` shows the look without changing anything.

- **Keys** go to your macOS login Keychain under `ai.freefall.app`, the same place the Freefall app keeps them. They are never written to the settings file.
- **Settings** go to `~/.config/freefall/config.toml`. Edit it freely; `freefall setup` keeps what you add.

## Voice (push to talk)

Hold the app's talk keys, say the task, let go. The brain turns the speech into text and runs it as a task, like upstream. Say "stop" to stop.

| choice | where your audio goes | download |
|---|---|---|
| `whisper:base` (setup's first choice) | stays on your Mac | 148 MB once |
| `whisper:small` | stays on your Mac | 488 MB once |
| `whisper:turbo` | stays on your Mac | 574 MB once |
| `whisper-local` | your own Whisper server on 127.0.0.1:8178 | none |
| `openai:<model>`, `groq:<model>` | OpenAI's or Groq's speech to text (needs that key) | none |

The local models are [whisper.cpp](https://github.com/ggerganov/whisper.cpp) models, run on the Mac's GPU (Metal). The download comes from Hugging Face at a pinned version, is checked by SHA-256, and goes to `~/Library/Application Support/Freefall/models/whisper-cpp`. `freefall speech-model list` shows what is installed; `freefall transcribe clip.wav` tries a recording.

## Settings

| setting | when not set | what it does |
|---|---|---|
| `provider` | `openrouter:google/gemini-3.1-flash-lite` | the model that sees the screen and plans |
| `stt` | `openai:gpt-4o-mini-transcribe` (setup offers `whisper:base` first) | push to talk, see above; `off` to type only |
| `stt_language` | `""` (detect) | `en`, `hi`, `es`, ... |
| `confirmations` | `true` | ask before send, delete, buy |
| `port` | `8765` | where the app finds the brain |
| `risk_threshold` | `0.6` | 0 to 1: lower asks before more actions |
| `max_turns` | 6 (Drive mode 10) | planning turns per task |
| `max_seconds` | `120` | time limit per task |
| `max_tokens` | `600` | longest model answer per turn |
| `frames_per_turn` | `1` | screenshots the model sees per turn |

`FREEFALL_*` environment variables and command-line flags override the file, for example `FREEFALL_PORT=9000 freefall` or `freefall serve --provider gemini:gemini-3.1-flash-lite`.

## What it does and does not speed up

Measured on this machine, same scripted client for both brains, 30 runs each ([`bench/speed.py`](bench/speed.py), raw numbers in [`bench/results/`](bench/results/)):

| measure | Python brain (p50) | Rust brain (p50) |
|---|---:|---:|
| start until listening | 150.1 ms | 1.4 ms |
| brain's own time for a 3-action task (no model delay) | 12.1 ms | 1.5 ms |
| request to first action, no model delay | 2.5 ms | 0.9 ms |
| memory when idle | 35.2 MB | 3.4 MB |
| peak memory after 30 tasks | 42.3 MB | 6.8 MB |
| what you install | Python 3.11+ and ~69 MB of packages | one 8.4 MB file (plus a speech model if you use local voice) |
| **request to done, with a 1.2 s model and 0.4 s safety check** | **2181.6 ms** | **2177.9 ms** |

The last row is the honest one. With a real model, a voice click in Freefall takes about two seconds, and nearly all of it is the model, speech to text and the safety decision. The brain's own work was already a few milliseconds in Python. Rewriting it in Rust makes it start instantly, use a tenth of the memory and ship as one file, but **it does not make the agent noticeably faster at doing things**. Faster models, fewer model calls and smaller screenshots would.

Machine: x86_64 Linux VM, 4 CPUs, Python 3.13. The "model" and "safety check" are stand-ins with fixed delays (the same 1200 ms and 400 ms that upstream's `BENCHMARKS.md` uses). Requests are typed, so speech to text time is not in these numbers. The binary was 6.4 MB when these were measured; whisper.cpp added 2 MB since.

## Does it behave the same?

- **Event by event:** [`bench/parity.py`](bench/parity.py) runs 20 scripted sessions against both brains and compares every event they send (ids and timings normalized). All 20 are identical, including push to talk (a spoken task, silence, an empty recording), confirmations approved and declined, quit and delete shortcuts that always ask, held keys, drags, repeated actions on a frozen screen, stopping mid-task, guide mode, instant commands and protocol errors.
- **Upstream's client tests:** the 6 end-to-end tests in `clients/core/tests/brain_e2e.rs` pass against the Rust brain.
- **Real Whisper on recorded clips:** on every push, GitHub builds the Mac binary, downloads `whisper:base` and runs [`scripts/voice-check.sh`](scripts/voice-check.sh) on upstream's recorded requests (made with macOS `say`), checking the words that come back and that silence is not heard as speech.
- **Safety gate:** the same rules as upstream (the gate crate in `clients/brain/gate` is upstream's own Rust gate). Sends, deletes, payments and password fields still ask; Esc twice still stops; the scripted demo model still runs in dry run only.

```sh
cd brain && cargo build --release
python bench/parity.py --python /path/to/venv/bin/python --upstream /path/to/freefall --rust brain/target/release/freefall
cd clients && FREEFALL_PYTHON=$PWD/../scripts/fake-brain-as-python cargo test -p freefall-client-core --test brain_e2e
```

## The Mac app

`app/` is upstream's Swift Mac app (macOS 14 or later) with its first-run window and overlay animations smoothed out. What it looks like at rest is the same; what changed is how it moves:

- **First run:** the step pills stay put and the highlight slides between them. Pages slide a short way in the direction you are going (Back reverses it) with a fade, and the title and body rise in one after the other.
- **Controls:** buttons sink a little when pressed and lift on hover, and the main button has a soft glow. Choice cards lift on hover and their Selected tag pops in. Segmented choices slide their highlight, switches spring, and status tags swap their symbol.
- **Permissions:** the Act, See and Hear tiles rise in turn and their check bounces when allowed. A row folds away smoothly when you turn its switch on in System Settings. On the "what is sent" page, a pulse runs along the dots toward who gets the data.
- **Overlay:** the status pill and the confirm pill grow out of the companion, and the pill stretches to new words instead of jumping.

With Reduce Motion on (System Settings > Accessibility > Display), each of these becomes a short fade or nothing.

Build and run it on your Mac (needs Xcode or the Command Line Tools):

```sh
cd app && scripts/bundle.sh          # builds app/build/Freefall.app
freefall                             # start the Rust brain first
open build/Freefall.app
```

The app finds a brain that is already listening on `ws://127.0.0.1:8765/v1/session` and uses it, so with `freefall` running it needs no Python. This build is signed ad hoc on your Mac, not by upstream, so macOS asks for Screen Recording, Accessibility and Microphone again.

The `mac app` GitHub workflow builds it on a GitHub Mac, runs its 456 tests and renders every first-run page in light and dark. The animations themselves have only been checked by building them; nobody has watched them on a real Mac yet.

## Not tested

- **The Mac app, a real screen and a real microphone.** Everything above ran in a Linux VM with a simulated app, or on a GitHub Mac with recorded clips. Nobody has driven a real Mac or talked to this brain through the app yet.
- **Real models.** The OpenAI-compatible (OpenAI, OpenRouter, DeepSeek, Vercel, Ollama, LM Studio), Anthropic API and Gemini API clients are written but were not run against the live services.

## Build from source

```sh
cd brain && cargo build --release                    # add --features metal on a Mac for GPU speech to text
./target/release/freefall                            # setup the first time, then listens on ws://127.0.0.1:8765/v1/session
```

The Freefall Mac app connects to a brain that is already listening on its brain address (default `ws://127.0.0.1:8765/v1/session`) instead of starting its own, so start `freefall` first, then open the app.

MCP (for Claude Code and other MCP clients), driving the app's session through the running brain:

```sh
claude mcp add freefall -- /path/to/freefall mcp
```

Keys come from `freefall setup` (Keychain) or the same environment variables as upstream (`OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, ...). Local models need no key.

## What is not ported yet

The port covers the planner loop, safety gate, confirmations, tasks, modes (dry run, background, guide), drawing, instant commands, the MCP server and the WebSocket and control-socket servers. These upstream features are missing:

- Live mode (hands-free talk), early transcription while you are still speaking, Gemini and DeepSeek speech to text, upstream's ONNX speech models (Parakeet, Canary), voice answers inserted into fields
- The ChatGPT/Codex CLI planner, remote safety deciders (a local decider stands in), Gemini thinking settings, the OpenAI Responses API
- Routines and recordings, app notes, the pointer lane, mid-task replanning and early done
- Run logs and telemetry files, MCP over HTTP and MCP's local-capture fallback, the local `run` command
- On Windows, the MCP control channel (it uses a Unix socket)
- Secret redaction in logs is simpler than upstream's

The Rust brain is about 9,900 lines against upstream's 24,000 lines of Python, mostly because of this list.

## Layout

- `brain/` the Rust brain (`freefall` binary)
- `app/` upstream's Swift Mac app, with smoother motion
- `clients/` upstream's Rust clients for Windows and Linux and the gate crate, unchanged except the gate's close-shortcut rule
- `protocol/` the wire protocol schema
- `bench/` parity and speed harnesses
- `scripts/voice-check.sh` the real Whisper check, `install.sh` the Mac installer
