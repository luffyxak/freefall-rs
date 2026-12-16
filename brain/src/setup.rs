//! `freefall setup`: pick the model, save its key, pick voice, once.
//! Keys go to the macOS login Keychain (service ai.freefall.app, account =
//! the key's environment variable name, the same place Freefall.app keeps
//! them); everything else goes to ~/.config/freefall/config.toml.
use std::io::{BufRead, Write};
use std::path::Path;

use crate::config::{Config, config_path};
use crate::provider::{KEY_ENVS, split_spec};
use crate::stt;
use crate::ui;

pub const KEYCHAIN_SERVICE: &str = "ai.freefall.app";

/// The environment variable a vendor's key is read from (first name).
pub fn key_env(vendor: &str) -> Option<&'static str> {
    if vendor == "groq" {
        return Some("GROQ_API_KEY");
    }
    KEY_ENVS.iter().find(|(v, _)| *v == vendor && *v != "openai-compatible").map(|(_, e)| e[0])
}

fn keychain_service() -> String {
    std::env::var("FREEFALL_KEYCHAIN_SERVICE").ok().filter(|s| !s.is_empty()).unwrap_or(KEYCHAIN_SERVICE.into())
}

/// Read a saved key. macOS: the login Keychain. Elsewhere: ~/.config/freefall/keys.toml (mode 600).
pub fn read_key(env: &str) -> Option<String> {
    if cfg!(target_os = "macos") {
        let out = std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", &keychain_service(), "-a", env, "-w"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let k = String::from_utf8(out.stdout).ok()?.trim().to_string();
        return (!k.is_empty()).then_some(k);
    }
    let raw = std::fs::read_to_string(keys_file()).ok()?;
    let t: toml::Table = raw.parse().ok()?;
    t.get(env).and_then(|v| v.as_str()).map(String::from).filter(|s| !s.is_empty())
}

fn keys_file() -> std::path::PathBuf {
    config_path().with_file_name("keys.toml")
}

/// Save a key. On macOS the key goes to `security` on its stdin, never on a command line.
pub fn save_key(env: &str, key: &str) -> Result<String, String> {
    if key.contains(['\n', '\r', '"', '\\']) {
        return Err("that key has characters keys never have; paste it again".into());
    }
    if cfg!(target_os = "macos") {
        let mut child = std::process::Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run /usr/bin/security: {e}"))?;
        let cmd = format!(
            "add-generic-password -U -s \"{}\" -a \"{env}\" -l \"Freefall {env}\" -w \"{key}\"\n",
            keychain_service()
        );
        child.stdin.take().ok_or("no stdin")?.write_all(cmd.as_bytes()).map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        let err = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() || err.contains("error") {
            return Err(format!("the Keychain refused the key ({})", err.trim()));
        }
        return Ok("your login Keychain".into());
    }
    let path = keys_file();
    let mut t: toml::Table =
        std::fs::read_to_string(&path).ok().and_then(|r| r.parse().ok()).unwrap_or_default();
    t.insert(env.into(), toml::Value::String(key.into()));
    write_private(&path, &toml::to_string(&t).map_err(|e| e.to_string())?)?;
    Ok(stt::path_display(&path))
}

fn write_private(path: &Path, body: &str) -> Result<(), String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    f.write_all(body.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Put saved keys for the model and speech vendor into this process's
/// environment, when the environment does not already have them. Call before
/// any thread starts.
pub fn load_saved_keys(cfg: &Config) {
    let live = [&cfg.live_provider, &cfg.grounder];
    for spec in [&cfg.provider, &cfg.stt].into_iter().chain(live.into_iter().filter(|_| cfg.live)) {
        let (vendor, _) = split_spec(spec);
        let Some(env) = key_env(&vendor) else { continue };
        let names = KEY_ENVS.iter().find(|(v, _)| *v == vendor).map(|(_, n)| *n).unwrap_or(&[]);
        if names.iter().chain([&env]).any(|n| std::env::var(n).is_ok_and(|v| !v.is_empty())) {
            continue;
        }
        if let Some(k) = read_key(env) {
            // SAFETY: called from main before the runtime or any thread starts.
            unsafe { std::env::set_var(env, k) };
        }
    }
}

// ------------------------------------------------------------- prompts

struct Choice {
    label: &'static str,
    spec: &'static str,
    note: &'static str,
}

const MODELS: &[Choice] = &[
    Choice { label: "Gemini", spec: "gemini:gemini-3.5-flash-lite", note: "Google AI Studio key, cheap and fast" },
    Choice { label: "OpenRouter", spec: "openrouter:google/gemini-3.1-flash-lite", note: "one key for many models" },
    Choice { label: "OpenAI", spec: "openai:gpt-6-luna", note: "OpenAI API key" },
    Choice { label: "Anthropic", spec: "anthropic:claude-haiku-5-5", note: "Anthropic API key (not a Claude plan)" },
    Choice { label: "Ollama", spec: "ollama:", note: "a model on this Mac, no key (needs a vision model)" },
    Choice { label: "Demo", spec: "fake:demo", note: "no model: a scripted dry run to try the app" },
];

fn ask(prompt: &str, default: &str) -> Result<String, String> {
    if default.is_empty() {
        print!("{prompt}: ");
    } else {
        print!("{prompt} [{default}]: ");
    }
    std::io::stdout().flush().ok();
    let mut line = String::new();
    let n = std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("setup stopped (no input)".into());
    }
    let line = line.trim().to_string();
    Ok(if line.is_empty() { default.to_string() } else { line })
}

fn pick(prompt: &str, options: &[String], default: usize) -> Result<usize, String> {
    for (i, o) in options.iter().enumerate() {
        println!("  {}. {o}", i + 1);
    }
    loop {
        let a = ask(prompt, &(default + 1).to_string())?;
        match a.parse::<usize>() {
            Ok(n) if (1..=options.len()).contains(&n) => return Ok(n - 1),
            _ => println!("  Type a number from 1 to {}.", options.len()),
        }
    }
}

/// Read a line without echoing it (a key).
fn ask_secret(prompt: &str) -> Result<String, String> {
    print!("{prompt}: ");
    std::io::stdout().flush().ok();
    #[cfg(unix)]
    let saved = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut t) == 0 {
            let old = t;
            t.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Some(old)
        } else {
            None
        }
    };
    let mut line = String::new();
    let r = std::io::stdin().lock().read_line(&mut line);
    #[cfg(unix)]
    if let Some(old) = saved {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &old) };
        println!();
    }
    r.map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

fn yes(prompt: &str, default: bool) -> Result<bool, String> {
    let hint = if default { "Y/n" } else { "y/N" };
    loop {
        let a = ask(prompt, hint)?;
        if a == hint {
            return Ok(default);
        }
        match a.to_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("  Type y or n."),
        }
    }
}

/// The current file's settings, or none.
fn current() -> toml::Table {
    std::fs::read_to_string(config_path()).ok().and_then(|r| r.parse().ok()).unwrap_or_default()
}

fn fancy() -> bool {
    ui::interactive()
}

/// Header for one question: a styled step in a terminal, a numbered line otherwise.
fn header(n: usize, title: &str, question: &str) {
    if fancy() {
        ui::step(n, 4, title, question);
    } else {
        println!("{n}) {question}");
    }
}

fn choose(label: &str, options: &[(String, String)], default: usize) -> Result<usize, String> {
    if fancy() {
        ui::select(label, options, default)
    } else {
        let w = options.iter().map(|o| o.0.chars().count()).max().unwrap_or(0);
        let lines: Vec<String> = options.iter().map(|(a, b)| format!("{a:<w$}  {b}")).collect();
        pick(label, &lines, default)
    }
}

fn text(label: &str, prompt: &str, default: &str) -> Result<String, String> {
    if fancy() { ui::input(label, prompt, default, false) } else { ask(prompt, default) }
}

fn toggle(label: &str, question: &str, default: bool) -> Result<bool, String> {
    if fancy() { ui::confirm(label, question, default) } else { yes(question, default) }
}

fn note(s: &str) {
    if fancy() { ui::info(s) } else { println!("  {s}") }
}

pub async fn run() -> Result<(), String> {
    let path = config_path();
    let old = current();
    let old_str = |k: &str| old.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let keys_place = if cfg!(target_os = "macos") {
        "your login Keychain"
    } else {
        "~/.config/freefall/keys.toml (only you can read it)"
    };
    if fancy() {
        ui::intro("setup · three questions, about a minute");
        ui::info(&format!("settings go to {}", stt::path_display(&path)));
        ui::info(&format!("keys go to {keys_place}"));
        println!();
    } else {
        println!("Freefall setup. Press Enter to keep the choice in [brackets].");
        println!("Settings go to {}; keys go to {keys_place}.\n", stt::path_display(&path));
    }

    // 1. The model that plans.
    header(1, "Model", "Which model should see your screen and plan the clicks?");
    let names: Vec<(String, String)> = MODELS.iter().map(|c| (c.label.to_string(), c.note.to_string())).collect();
    let old_provider = old_str("provider");
    let default = MODELS
        .iter()
        .position(|c| !old_provider.is_empty() && split_spec(&old_provider).0 == split_spec(c.spec).0)
        .unwrap_or(0);
    let i = choose("Model", &names, default)?;
    let choice = &MODELS[i];
    let suggested = if !old_provider.is_empty() && split_spec(&old_provider).0 == split_spec(choice.spec).0 {
        old_provider.clone()
    } else {
        choice.spec.to_string()
    };
    let provider = if choice.label == "Demo" {
        choice.spec.to_string()
    } else if choice.label == "Ollama" {
        let m = text("Ollama", "Ollama model name (as in `ollama list`)", split_spec(&suggested).1.as_str())?;
        if m.is_empty() {
            return Err("an Ollama model name is needed; run `ollama list` to see yours".into());
        }
        format!("ollama:{m}")
    } else {
        let spec = text("Model id", "Model", &suggested)?;
        if split_spec(&spec).0 != split_spec(choice.spec).0 {
            return Err(format!("{spec} is not a {} model", choice.label));
        }
        spec
    };
    let vendor = split_spec(&provider).0;
    if let Some(env) = key_env(&vendor) {
        ensure_key(choice.label, env)?;
    }

    // 2. Voice.
    println!();
    header(2, "Voice", "Push to talk: how should your voice become text?");
    let local: Vec<&stt::LocalModel> = stt::MODELS.iter().filter(|m| m.spec != "whisper:tiny").collect();
    let mut voice: Vec<(String, String)> = local
        .iter()
        .map(|m| (format!("Whisper {}", m.spec.trim_start_matches("whisper:")), format!("on this Mac · {}", m.about)))
        .collect();
    voice.push(("OpenAI".into(), "audio goes to OpenAI, needs an OpenAI key".into()));
    voice.push(("Off".into(), "type tasks only".into()));
    let old_stt = old_str("stt");
    let default = if old_stt.is_empty() {
        0
    } else if let Some(p) = local.iter().position(|m| m.spec == old_stt) {
        p
    } else if old_stt.starts_with("openai:") {
        local.len()
    } else if old_stt == "off" {
        local.len() + 1
    } else {
        0
    };
    let v = choose("Voice", &voice, default)?;
    let stt_spec = if v < local.len() {
        let m = local[v];
        if stt::installed(m) {
            note(&format!("{} is already on this Mac", m.spec));
        } else if fancy() {
            ui::info("downloaded once; your voice never leaves this Mac");
            let mut bar = ui::Bar::new(m.spec, m.bytes);
            stt::install(m, move |p| bar.set(p)).await?;
            ui::answered("Model file", &format!("{:.0} MB", m.bytes as f64 / 1e6), "downloaded and checked");
        } else {
            println!("  Downloading {} once ({:.0} MB). It stays on this Mac; voice never leaves it.", m.spec, m.bytes as f64 / 1e6);
            stt::install(m, stt::progress_printer(m)).await?;
            println!("  Saved to {}", stt::path_display(&stt::model_path(m)));
        }
        m.spec.to_string()
    } else if v == local.len() {
        ensure_key("OpenAI", "OPENAI_API_KEY")?;
        "openai:gpt-4o-mini-transcribe".to_string()
    } else {
        "off".to_string()
    };
    let lang = if stt_spec == "off" {
        String::new()
    } else {
        loop {
            let l = text(
                "Language",
                "Language you speak (en, hi, es ... or auto to detect)",
                &Some(old_str("stt_language")).filter(|s| !s.is_empty()).unwrap_or_else(|| "auto".into()),
            )?;
            match stt::normalize_language(&l) {
                Ok(code) => break code,
                Err(e) => note(&e),
            }
        }
    };

    // 3. Ask before risky steps.
    println!();
    let old_conf = old.get("confirmations").and_then(|v| v.as_bool()).unwrap_or(true);
    let confirmations = if fancy() {
        header(3, "Safety", "Ask you before risky actions like send, delete or buy?");
        toggle("Asks first", "Ask first?", old_conf)?
    } else {
        toggle("Asks first", "3) Ask you before risky actions like send, delete or buy?", old_conf)?
    };

    // 4. Live mode.
    println!();
    let old_live = old.get("live").and_then(|v| v.as_bool()).unwrap_or(false);
    let live_q = "Turn on Live mode (talk hands-free while Freefall watches)?";
    header(4, "Live", live_q);
    note("While Live is on, your microphone and screen stream to Google's Gemini Live model.");
    note("It needs a Gemini key from AI Studio. Live is free on a free key (Google may use what you");
    note("send to improve its products); a paid key costs about 2 to 3 US cents a minute instead.");
    let live = toggle("Live", if fancy() { "Allow Live mode?" } else { "  Allow Live mode?" }, old_live)?;
    if live && vendor != "gemini" {
        ensure_key("Gemini", "GEMINI_API_KEY")?;
    }

    write_config(&path, &old, &provider, &stt_spec, &lang, confirmations, live)?;
    if fancy() {
        let voice_line = match stt_spec.as_str() {
            "off" => ui::dim("off, type tasks"),
            s if s.starts_with("whisper:") => format!("{}  {}", ui::accent(s), ui::dim("on this Mac")),
            s => ui::accent(s),
        };
        let mut rows = vec![("Model", ui::accent(&provider)), ("Voice", voice_line)];
        if stt_spec != "off" {
            rows.push(("Language", if lang.is_empty() { ui::dim("auto") } else { lang.clone() }));
        }
        rows.push(("Asks first", if confirmations { "yes".into() } else { ui::warn("no") }));
        rows.push(("Live", if live { format!("{}  {}", ui::accent("on"), ui::dim("Gemini Live, turn it on in the app")) } else { ui::dim("off") }));
        rows.push(("Settings", ui::dim(&stt::path_display(&path))));
        ui::card(
            "Freefall is set up",
            &rows,
            &[format!("Next: run {} and open the Freefall app.", ui::strong("freefall"))],
        );
    } else {
        println!("\nSaved {}.", stt::path_display(&path));
        println!("Next: run `freefall` to start the brain, then open the Freefall app. It connects by itself.");
    }
    Ok(())
}

fn ensure_key(label: &str, env: &str) -> Result<(), String> {
    let have = std::env::var(env).ok().filter(|s| !s.is_empty()).is_some() || read_key(env).is_some();
    if have && !toggle("Key", &format!("A {label} key is already saved. Replace it?"), false)? {
        return Ok(());
    }
    loop {
        let k = if fancy() {
            ui::input("Key", &format!("{label} API key {}", ui::dim("(hidden, enter to skip)")), "", true)?
        } else {
            ask_secret(&format!("  Paste your {label} API key (hidden; Enter to skip)"))?
        };
        if k.is_empty() {
            if fancy() {
                ui::warning(&format!("No key yet. Tasks will say it is missing until you run freefall setup or set {env}."));
            } else {
                println!("  Skipped. Tasks will say the key is missing until you run freefall setup again or set {env}.");
            }
            return Ok(());
        }
        match save_key(env, &k) {
            Ok(place) => {
                if fancy() {
                    ui::answered("Key", "saved", &format!("in {place}"));
                } else {
                    println!("  Saved to {place}.");
                }
                return Ok(());
            }
            Err(e) => note(&e),
        }
    }
}

fn q(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

fn write_config(
    path: &Path,
    old: &toml::Table,
    provider: &str,
    stt_spec: &str,
    lang: &str,
    confirmations: bool,
    live: bool,
) -> Result<(), String> {
    fn line(setting: String, note: &str) -> String {
        format!("{setting:<44} # {note}\n")
    }
    let mut body = String::from(
        "# Freefall (Rust brain) settings. `freefall setup` wrote this; edit it freely.\n\
         # Environment variables (FREEFALL_*) and command-line flags win over this file.\n\n",
    );
    body += &line(format!("provider = {}", q(provider)), "the model that sees the screen and plans");
    body += &line(format!("stt = {}", q(stt_spec)), "push to talk: whisper:base|small|turbo, openai:<model>, or off");
    body += &line(format!("stt_language = {}", q(lang)), "\"\" detects the language; or en, hi, es ...");
    body += &line(format!("confirmations = {confirmations}"), "ask before risky actions (send, delete, buy)");
    body += &line(format!("live = {live}"), "allow Live mode: mic and screen stream to Gemini Live");
    let mine = ["provider", "stt", "stt_language", "confirmations", "live"];
    let kept: Vec<(&String, &toml::Value)> = old.iter().filter(|(k, _)| !mine.contains(&k.as_str())).collect();
    if !kept.is_empty() {
        body.push_str("\n# Your other settings\n");
        for (k, v) in &kept {
            body.push_str(&format!("{k} = {v}\n"));
        }
    }
    let extra = [
        ("port = 8765", "where the app finds the brain"),
        ("risk_threshold = 0.6", "0 to 1: lower asks before more actions"),
        ("max_turns = 6", "planning turns per task (unset: 6, Drive mode 10)"),
        ("max_seconds = 120", "time limit per task"),
        ("max_tokens = 600", "longest model answer per turn"),
        ("frames_per_turn = 1", "screenshots the model sees per turn"),
        ("live_provider = \"gemini-live:gemini-4-live\"", "the Live mode model"),
        ("grounder = \"gemini:gemini-3.5-flash-lite\"", "finds what Live mode names on screen"),
    ];
    let unused: Vec<_> =
        extra.iter().filter(|(s, _)| !kept.iter().any(|(k, _)| s.split(' ').next() == Some(k.as_str()))).collect();
    if !unused.is_empty() {
        body.push_str("\n# More settings (remove the # to use one):\n");
        for (s, note) in unused {
            body += &line(format!("# {s}"), note);
        }
    }
    // Check it reads back before replacing the old file.
    let table: toml::Table = body.parse().map_err(|e| format!("internal error writing settings: {e}"))?;
    Config::default().apply(&table)?;
    write_private(path, &body)
}
