//! `freefall`: the brain's command line (cli.py serve / mcp, scripts/fake_brain.py).
use std::process::ExitCode;

use freefall_brain::config::Config;
use freefall_brain::provider::{KEY_ENVS, api_key, key_vendor};
use freefall_brain::server;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "freefall (Rust brain)

usage:
  freefall                     start the brain with your saved settings (runs setup the first time)
  freefall setup               pick the model, save its key, pick voice; saved for next time
  freefall serve [--host 127.0.0.1] [--port 8765] [--provider SPEC] [--decider SPEC]
                 [--stt SPEC] [--stt-language CODE] [--runs-dir DIR] [--pointer P] [--config FILE]
  freefall speech-model list | install [whisper:base|small|turbo|tiny]
  freefall transcribe FILE.wav [--stt SPEC] [--stt-language CODE]
                               speech to text on a recording (checks your voice setup)
  freefall mcp                 MCP tools over stdio, driving the app's session
  freefall fake-brain --data-dir DIR [--provider fake:demo]
                               scripted model on a free loopback port (client tests)
  freefall version";

/// The value of `--name v` or `--name=v`, the last one given.
fn flag(args: &[String], name: &str) -> Result<Option<String>, String> {
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == name {
            let v = args.get(i + 1).ok_or(format!("{name} needs a value"))?;
            found = Some(v.clone());
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            found = Some(v.to_string());
        }
        i += 1;
    }
    Ok(found)
}

fn check_flags(args: &[String], known: &[&str]) -> Result<(), String> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let name = a.split('=').next().unwrap_or(a);
        if !known.contains(&name) {
            return Err(format!("unknown argument {a}"));
        }
        i += if a.contains('=') { 1 } else { 2 };
    }
    Ok(())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        return match cmd_default() {
            Ok(code) => ExitCode::from(code),
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(2)
            }
        };
    };
    let rest = &args[1..];
    let out = match cmd.as_str() {
        "serve" => cmd_serve(rest),
        "setup" => cmd_setup(rest),
        "speech-model" => cmd_speech_model(rest),
        "transcribe" => cmd_transcribe(rest),
        "fake-brain" => cmd_fake_brain(rest),
        "mcp" => cmd_mcp(rest),
        "version" | "--version" | "-V" => {
            println!("freefall {VERSION} (Rust brain)");
            Ok(0)
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(0)
        }
        other => Err(format!("unknown command {other}\n\n{USAGE}")),
    };
    match out {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

fn has_key(spec: &str) -> bool {
    key_vendor(spec).is_none_or(|v| api_key(&v).is_some())
}

/// Plain `freefall`: setup the first time, then serve with the saved settings.
fn cmd_default() -> Result<u8, String> {
    if !freefall_brain::config::config_path().is_file() {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return Err(format!("no settings yet: run `freefall setup` first\n\n{USAGE}"));
        }
        if !freefall_brain::ui::fancy_out() {
            println!("No settings yet. Let's set Freefall up (takes a minute).\n");
        }
        runtime().block_on(freefall_brain::setup::run())?;
        println!();
    }
    cmd_serve(&[])
}

fn cmd_setup(args: &[String]) -> Result<u8, String> {
    check_flags(args, &[])?;
    runtime().block_on(freefall_brain::setup::run())?;
    Ok(0)
}

fn cmd_speech_model(args: &[String]) -> Result<u8, String> {
    use freefall_brain::stt;
    match args.first().map(String::as_str) {
        None | Some("list") => {
            println!("Speech models (Whisper on this computer), saved in {}:", stt::path_display(&stt::models_root()));
            for m in stt::MODELS {
                let mark = if stt::installed(m) { "downloaded" } else { "-" };
                println!("  {:<15} {:<11} {}", m.spec, mark, m.about);
            }
            Ok(0)
        }
        Some("install") => {
            let spec = args.get(1).map(String::as_str).unwrap_or(stt::DEFAULT_LOCAL);
            let m = stt::local_model(spec).ok_or(format!("unknown speech model {spec}: try whisper:base"))?;
            if stt::installed(m) {
                println!("{} is already downloaded.", m.spec);
                return Ok(0);
            }
            let path = runtime().block_on(stt::install(m, stt::progress_printer(m)))?;
            println!("Saved {}", stt::path_display(&path));
            Ok(0)
        }
        Some(other) => Err(format!("unknown speech-model command {other}: use list or install")),
    }
}

fn cmd_transcribe(args: &[String]) -> Result<u8, String> {
    let file = args.first().filter(|a| !a.starts_with("--")).ok_or("transcribe needs a WAV file")?.clone();
    check_flags(&args[1..], &["--stt", "--stt-language", "--config"])?;
    let (mut cfg, _) = Config::load_from(flag(args, "--config")?.as_deref())?;
    if let Some(v) = flag(args, "--stt")? {
        cfg.stt = v;
    }
    if let Some(v) = flag(args, "--stt-language")? {
        cfg.stt_language = v;
    }
    freefall_brain::setup::load_saved_keys(&cfg);
    let wav = std::fs::read(&file).map_err(|e| format!("cannot read {file}: {e}"))?;
    // The same checks push to talk makes: silence is never sent to the
    // recognizer, and noise tags like "[BLANK_AUDIO]" count as nothing heard.
    let (pcm, rate) = freefall_brain::stt::read_wav(&wav)?;
    if !freefall_brain::stt::heard_speech(&pcm, rate) {
        eprintln!("No speech heard");
        return Ok(1);
    }
    let t0 = std::time::Instant::now();
    let raw = runtime().block_on(freefall_brain::stt::transcribe_wav(&cfg.stt, &cfg.stt_language, &wav))?;
    eprintln!("({} in {} ms)", cfg.stt, t0.elapsed().as_millis());
    let text = freefall_brain::stt::clean_transcript(&raw);
    if text.is_empty() {
        eprintln!("No speech heard");
        return Ok(1);
    }
    println!("{text}");
    Ok(0)
}

fn cmd_serve(args: &[String]) -> Result<u8, String> {
    use freefall_brain::stt;
    check_flags(
        args,
        &["--host", "--port", "--provider", "--decider", "--stt", "--stt-language", "--runs-dir", "--pointer", "--config"],
    )?;
    let (mut cfg, file) = Config::load_from(flag(args, "--config")?.as_deref())?;
    if let Some(h) = flag(args, "--host")? {
        cfg.host = h;
    }
    if let Some(p) = flag(args, "--port")? {
        cfg.port = p.parse().map_err(|_| format!("invalid --port {p}"))?;
    }
    if let Some(v) = flag(args, "--provider")? {
        cfg.provider = v;
    }
    if let Some(v) = flag(args, "--decider")? {
        cfg.decider = v;
    }
    if let Some(v) = flag(args, "--stt")? {
        cfg.stt = v;
    }
    if let Some(v) = flag(args, "--stt-language")? {
        cfg.stt_language = v;
    }
    if let Some(v) = flag(args, "--runs-dir")? {
        cfg.runs_dir = v;
    }
    if let Some(v) = flag(args, "--pointer")? {
        cfg.pointer = v;
    }
    stt::normalize_language(&cfg.stt_language)?;
    freefall_brain::setup::load_saved_keys(&cfg);
    let (host, port) = (cfg.host.clone(), cfg.port);
    // The start screen: styled rows in a terminal, plain lines when piped
    // (the app and scripts read those).
    let fancy = freefall_brain::ui::fancy_out() && std::env::var("FREEFALL_EXIT_WITH_APP").as_deref() != Ok("1");
    use freefall_brain::ui;
    if fancy {
        println!(
            "\n  {}  {}\n",
            ui::accent(&ui::strong("f r e e f a l l")),
            ui::dim(&format!("{VERSION} · Rust brain · {} {}", std::env::consts::OS, std::env::consts::ARCH))
        );
    } else {
        println!("freefall {VERSION} (Rust brain, {} {})", std::env::consts::OS, std::env::consts::ARCH);
    }
    if let Some(f) = &file {
        if fancy {
            ui::status(true, "Settings", &ui::dim(&stt::path_display(f)), "");
        } else {
            println!("settings: {}", stt::path_display(f));
        }
    }
    let decider_vendor = cfg.decider.split(':').next().unwrap_or("").to_string();
    if decider_vendor != "fake" && decider_vendor != "local" {
        if !fancy {
            println!("note: safety checker {} is not in the Rust brain, using the offline 'local' checker", cfg.decider);
        }
        cfg.decider = "local".into();
    }
    let key_ok = has_key(&cfg.provider);
    if fancy {
        if key_ok {
            ui::status(true, "Model", &ui::accent(&cfg.provider), "");
        } else {
            let vendor = key_vendor(&cfg.provider).unwrap_or_default();
            let env = KEY_ENVS.iter().find(|(k, _)| *k == vendor).map(|(_, e)| e[0]).unwrap_or("a key");
            ui::status(false, "Model", &ui::accent(&cfg.provider), &format!("no {env} saved · run freefall setup"));
        }
        let note = if cfg.decider == "local" { "on-device checker" } else { "" };
        if cfg.confirmations {
            ui::status(true, "Safety", "asks before risky actions", note);
        } else {
            ui::status(false, "Safety", &ui::warn("does not ask before risky actions"), "freefall setup changes this");
        }
    } else if !key_ok {
        let vendor = key_vendor(&cfg.provider).unwrap_or_default();
        let env = KEY_ENVS.iter().find(|(k, _)| *k == vendor).map(|(_, e)| e[0]).unwrap_or("a key");
        println!(
            "note: model {} needs {env}, which is not saved: tasks will fail until you run `freefall setup` (or export {env}=...), or pick another model",
            cfg.provider
        );
    }
    let mut download = None;
    match stt::local_model(&cfg.stt) {
        Some(m) if stt::installed(m) => {
            if fancy {
                ui::status(true, "Voice", &ui::accent(m.spec), "push to talk · on this Mac");
            } else {
                println!("voice: push to talk with {} on this computer (audio never leaves it)", m.spec);
            }
            stt::preload(&cfg.stt);
        }
        Some(m) => {
            if fancy {
                ui::status(false, "Voice", &ui::accent(m.spec), &format!("downloading once, {:.0} MB", m.bytes as f64 / 1e6));
            } else {
                println!("voice: downloading {} once ({:.0} MB); push to talk works when it finishes", m.spec, m.bytes as f64 / 1e6);
            }
            download = Some(m);
        }
        None if cfg.stt == "off" || cfg.stt.is_empty() => {
            if fancy {
                ui::status(false, "Voice", &ui::dim("off"), "type tasks · freefall setup turns it on");
            } else {
                println!("voice: off (type tasks; `freefall setup` turns it on)")
            }
        }
        None => {
            if fancy {
                ui::status(true, "Voice", &ui::accent(&cfg.stt), "push to talk");
            } else {
                println!("voice: push to talk with {}", cfg.stt)
            }
        }
    }
    if std::env::var("FREEFALL_EXIT_WITH_APP").as_deref() == Ok("1") {
        exit_with_app();
    }
    let rt = runtime();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                let check =
                    if cfg!(windows) { format!("netstat -ano | findstr :{port}") } else { format!("lsof -i :{port}") };
                eprintln!(
                    "error: port {port} is already in use. Another brain may be running (check with: {check}), or pass --port."
                );
                return Ok(2);
            }
            Err(e) => return Err(e.to_string()),
        };
        if fancy {
            ui::status(true, "Listening", &ui::accent(&format!("ws://{host}:{port}")), "");
            println!("\n  {}\n", ui::dim("Open the Freefall app; it connects by itself. Ctrl+C stops the brain."));
        } else {
            println!(
                "brain listening on ws://{host}:{port}/v1/session (provider={} decider={})",
                cfg.provider, cfg.decider
            );
            println!("open the Freefall app now; it connects to this brain. Ctrl+C stops it.");
        }
        if let Some(m) = download {
            let spec = cfg.stt.clone();
            tokio::task::spawn_local(async move {
                let r = if fancy {
                    let mut bar = ui::Bar::new(m.spec, m.bytes);
                    stt::install(m, move |p| bar.set(p)).await
                } else {
                    stt::install(m, stt::progress_printer(m)).await
                };
                match r {
                    Ok(_) => {
                        if fancy {
                            ui::status(true, "Voice", &ui::accent(m.spec), "ready · push to talk");
                        } else {
                            println!("voice: {} ready", m.spec);
                        }
                        stt::preload(&spec);
                    }
                    Err(e) if fancy => {
                        print!("\r\x1b[2K");
                        ui::status(false, "Voice", &ui::dim(m.spec), &e);
                    }
                    Err(e) => println!("\nvoice: {e}"),
                }
            });
        }
        tokio::select! {
            r = server::serve(listener, port, cfg) => r.map(|_| 0),
            _ = tokio::signal::ctrl_c() => Ok(0),
        }
    })
}

/// Quit when the app that started this brain goes away (its pipe to stdin closes).
fn exit_with_app() {
    std::thread::spawn(|| {
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
        std::process::exit(0);
    });
}

fn cmd_fake_brain(args: &[String]) -> Result<u8, String> {
    check_flags(args, &["--data-dir", "--provider"])?;
    let data_dir = flag(args, "--data-dir")?.ok_or("--data-dir is required")?;
    let cfg = Config {
        provider: flag(args, "--provider")?.unwrap_or_else(|| "fake:demo".into()),
        decider: "fake".into(),
        stt: "fake:search".into(),
        data_dir,
        ..Config::default()
    };
    let rt = runtime();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        println!("PORT {port}");
        let hub = server::Hub::new(cfg);
        let stdin_closed = async {
            let mut buf = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut tokio::io::stdin(), &mut buf).await;
        };
        tokio::select! {
            _ = server::accept_ws(hub, listener) => {}
            _ = stdin_closed => {}
        }
        Ok(0)
    })
}

// ------------------------------------------------------------------- MCP

fn tool_list() -> Value {
    let mode = json!({"type": "string", "enum": ["dry-run", "background", "drive", "guide"]});
    let opt = |t: Value| json!({"anyOf": [t, {"type": "null"}], "default": null});
    json!([
        {"name": "freefall_observe", "description": "Return the latest JPEG, frame sequence, mode, label and task states.",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "freefall_run_task", "description": "Start a task in `mode`, or in the app's current mode (Background by default; dry-run\nwithout the app). Poll freefall_task_status with task_id. Drive needs explicit app consent.",
         "inputSchema": {"type": "object", "properties": {
             "text": {"type": "string"}, "mode": opt(mode.clone()),
             "provider": opt(json!({"type": "string"})), "decider": opt(json!({"type": "string"}))},
             "required": ["text"]}},
        {"name": "freefall_task_status", "description": "Look up one task by numeric ID, including notes and completion state.",
         "inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}},
        {"name": "freefall_tasks", "description": "List this session's active, queued, done and stopped tasks.",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "freefall_act", "description": "Run validated command lines in order through safety in the current mode. Coordinates are JPEG pixels.",
         "inputSchema": {"type": "object", "properties": {"lines": {"type": "array", "items": {"type": "string"}}}, "required": ["lines"]}},
        {"name": "freefall_point", "description": "Hand one short mouse step, e.g. 'Click the \"Apply\" button', to the pointer lane (Dexter).\nIts clicks, moves and scrolls run through safety in the current mode. Needs FREEFALL_POINTER\nand a client capturing one target app.",
         "inputSchema": {"type": "object", "properties": {"instruction": {"type": "string"}}, "required": ["instruction"]}},
        {"name": "freefall_decide", "description": "Ask predicate, choice (options) or score (levels) questions about the screen without acting.",
         "inputSchema": {"type": "object", "properties": {"questions": {"type": "array", "items": {"type": "object", "properties": {
             "name": {"type": "string"}, "kind": {"type": "string", "enum": ["predicate", "choice", "score"]},
             "instructions": {"type": "string"}, "options": opt(json!({"type": "array", "items": {"type": "string"}})),
             "levels": opt(json!({"type": "integer", "minimum": 2, "maximum": 10}))},
             "required": ["name", "kind", "instructions"]}}}, "required": ["questions"]}},
        {"name": "freefall_stop", "description": "Cancel the current task and pending commands. A fresh frame is required to resume.",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "freefall_set_mode", "description": "Select a supported input mode while idle. Only the app can grant drive consent.",
         "inputSchema": {"type": "object", "properties": {"mode": mode}, "required": ["mode"]}},
    ])
}

async fn bridge(port: u16, op: &str, mut args: Map<String, Value>) -> Result<Value, String> {
    args.insert("op".into(), json!(op));
    let resp = server::control_call(port, &Value::Object(args)).await?;
    if let Some(e) = resp.get("error") {
        return Err(e.as_str().unwrap_or("control request failed").to_string());
    }
    if let Some(v) = resp.get("value") {
        return Ok(v.clone());
    }
    Err("no Freefall app is connected to the brain on this port: open the app (or a client) first. \
         The Rust brain has no screen capture of its own for MCP."
        .into())
}

fn wrap(v: Value) -> Value {
    let text = |v: &Value| json!({"type": "text", "text": v.to_string()});
    match &v {
        Value::Array(items) => json!({
            "content": items.iter().map(|i| match i {
                Value::String(s) => json!({"type": "text", "text": s}),
                other => text(other),
            }).collect::<Vec<_>>(),
            "structuredContent": {"result": v},
            "isError": false,
        }),
        Value::Object(_) => json!({"content": [text(&v)], "structuredContent": v, "isError": false}),
        other => json!({"content": [text(other)], "isError": false}),
    }
}

async fn call_tool(port: u16, name: &str, args: Map<String, Value>) -> Result<Value, String> {
    let op = match name {
        "freefall_observe" => {
            let mut data = bridge(port, "observe", args).await?;
            let jpeg = data.as_object_mut().and_then(|m| m.remove("jpeg")).unwrap_or(Value::Null);
            return Ok(json!({
                "content": [{"type": "text", "text": data.to_string()}, {"type": "image", "data": jpeg, "mimeType": "image/jpeg"}],
                "isError": false,
            }));
        }
        "freefall_point" => {
            let instruction = args.get("instruction").and_then(Value::as_str).ok_or("instruction is required")?;
            let quoted = instruction.replace('\\', "\\\\").replace('"', "\\\"");
            let mut a = Map::new();
            a.insert("lines".into(), json!([format!("point \"{quoted}\"")]));
            return bridge(port, "act", a).await.map(wrap);
        }
        "freefall_run_task" => "run_task",
        "freefall_task_status" => "task_status",
        "freefall_tasks" => "tasks",
        "freefall_act" => "act",
        "freefall_decide" => "decide",
        "freefall_stop" => "stop",
        "freefall_set_mode" => "set_mode",
        other => return Err(format!("Unknown tool: {other}")),
    };
    bridge(port, op, args).await.map(wrap)
}

fn cmd_mcp(args: &[String]) -> Result<u8, String> {
    if flag(args, "--http")?.is_some() {
        return Err("MCP over HTTP is not in the Rust brain yet: use stdio (`freefall mcp`)".into());
    }
    check_flags(args, &[])?;
    let port: u16 = std::env::var("FREEFALL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or_else(|| Config::load_from(None).map(|(c, _)| c.port).unwrap_or(8765));
    let rt = runtime();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let mut stdout = tokio::io::stdout();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                let e = json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}});
                let _ = stdout.write_all(format!("{e}\n").as_bytes()).await;
                let _ = stdout.flush().await;
                continue;
            };
            let Some(id) = msg.get("id").cloned() else { continue }; // a notification
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let params = msg.get("params").cloned().unwrap_or(json!({}));
            let reply = match method {
                "initialize" => Ok(json!({
                    "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "freefall", "version": VERSION},
                })),
                "ping" => Ok(json!({})),
                "tools/list" => Ok(json!({"tools": tool_list()})),
                "tools/call" => {
                    let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let a = params.get("arguments").and_then(Value::as_object).cloned().unwrap_or_default();
                    Ok(match call_tool(port, &name, a).await {
                        Ok(v) => v,
                        Err(e) => json!({
                            "content": [{"type": "text", "text": format!("Error executing tool {name}: {e}")}],
                            "isError": true,
                        }),
                    })
                }
                _ => Err(json!({"code": -32601, "message": format!("Method not found: {method}")})),
            };
            let out = match reply {
                Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e}),
            };
            if stdout.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                break;
            }
            let _ = stdout.flush().await;
        }
        Ok(0)
    })
}
