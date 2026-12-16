//! Model providers: stream the planner's reply as text chunks.
//! `fake` (scripted, for tests and offline benchmarks), OpenAI-compatible
//! Chat Completions (OpenAI, OpenRouter, DeepSeek, Vercel, Ollama, LM Studio,
//! vLLM), Gemini and Anthropic (API keys only). Each runs in its own local
//! task and hands chunks over a channel.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::commands::model_space;
use crate::frame::FrameRef;

pub const DEFAULT_SCRIPT: &str = "open \"Safari\"\nwait 500\ndone \"opened Safari (scripted)\"\n";

pub fn demo_script(size: Option<(i64, i64)>) -> String {
    let (mut x, mut y) = (640, 360);
    if let Some((w, h)) = size {
        if x >= w || y >= h {
            x = w.div_euclid(2);
            y = h.div_euclid(2);
        }
    }
    format!(
        "say \"This is a dry run. I plan every click and key, and post nothing.\"\nmove {x} {y}\nclick {x} {y}\ntype \"hello from Freefall\"\ndone \"dry run finished, nothing was sent to your apps\"\n"
    )
}

pub const KEY_ENVS: &[(&str, &[&str])] = &[
    ("openai", &["OPENAI_API_KEY"]),
    ("anthropic", &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"]),
    ("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    ("openrouter", &["OPENROUTER_API_KEY"]),
    ("deepseek", &["DEEPSEEK_API_KEY"]),
    ("vercel", &["AI_GATEWAY_API_KEY"]),
    ("openai-compatible", &["OPENAI_COMPATIBLE_API_KEY"]),
];

pub const BASE_URLS: &[(&str, &str)] = &[
    ("openai", "https://api.openai.com/v1"),
    ("anthropic", "https://api.anthropic.com/v1"),
    ("gemini", "https://generativelanguage.googleapis.com/v1beta"),
    ("openrouter", "https://openrouter.ai/api/v1"),
    ("deepseek", "https://api.deepseek.com"),
    ("vercel", "https://ai-gateway.vercel.sh/v1"),
    ("ollama", "http://localhost:11434/v1"),
    ("lmstudio", "http://localhost:1234/v1"),
    ("vllm", "http://localhost:8000/v1"),
    ("openai-compatible", "http://localhost:8000/v1"),
];

pub const VENDOR_NAMES: &[(&str, &str)] = &[
    ("openrouter", "OpenRouter"),
    ("openai", "OpenAI"),
    ("anthropic", "Anthropic"),
    ("gemini", "Gemini"),
    ("deepseek", "DeepSeek"),
    ("vercel", "Vercel AI Gateway"),
    ("typesafe", "Typesafe"),
];

/// "vendor:model" with vendor aliases resolved.
pub fn split_spec(spec: &str) -> (String, String) {
    let (v, m) = spec.split_once(':').unwrap_or((spec, ""));
    let v = match v.trim().to_lowercase().as_str() {
        "claude" => "anthropic".to_string(),
        "google" => "gemini".to_string(),
        "openai-responses" => "openai".to_string(),
        other => other.to_string(),
    };
    (v, m.trim().to_string())
}

/// The vendor whose key a spec needs, or None (fake and local servers).
pub fn key_vendor(spec: &str) -> Option<String> {
    let (v, _) = split_spec(spec);
    KEY_ENVS.iter().any(|(k, _)| *k == v && v != "openai-compatible").then_some(v)
}

pub fn api_key(vendor: &str) -> Option<String> {
    let names = KEY_ENVS.iter().find(|(k, _)| *k == vendor)?.1;
    names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))
}

pub fn base_url(vendor: &str) -> String {
    let env = format!("FREEFALL_{}_BASE_URL", vendor.to_uppercase().replace('-', "_"));
    std::env::var(env)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| BASE_URLS.iter().find(|(k, _)| *k == vendor).map(|(_, u)| u.to_string()))
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string()
}

/// Gemini API names that now route to another model (Gemini deprecations
/// page, December 2026).
const ROUTED: &[(&str, &str)] = &[
    ("gemini-2.5-flash", "gemini-3.5-flash-lite"),
    ("gemini-2.5-pro", "gemini-3.8-flash"),
    ("gemini-3.5-flash", "gemini-3.6-flash"),
    ("gemini-3.7-flash", "gemini-3.8-flash"),
    ("gemini-4-argon", "gemini-4-carbon"),
];

/// Wait before trying an overloaded Gemini model again.
const BUSY_WAIT: Duration = Duration::from_millis(1200);
/// How long a stand-in model keeps answering after the main one was busy.
const BUSY_HOLD: Duration = Duration::from_secs(180);

/// Google says the model is overloaded or out of quota: try again elsewhere.
fn overloaded(r: &Result<(), String>) -> bool {
    matches!(r, Err(e) if ["HTTP 429 ", "HTTP 500 ", "HTTP 503 ", "HTTP 504 "].iter().any(|p| e.starts_with(p)))
}

/// Lighter Gemini models to stand in for a busy one, lightest first. Each
/// model has its own quota, also on a free key.
pub fn gemini_fallbacks(model: &str) -> Vec<&'static str> {
    let bare = model.trim_start_matches("models/");
    let routed = ROUTED.iter().find(|(old, _)| *old == bare).map(|(_, new)| *new).unwrap_or(bare);
    ["gemini-3.5-flash-lite", "gemini-3.6-flash", "gemini-3.1-flash-lite"]
        .into_iter()
        .filter(|m| *m != bare && *m != routed)
        .take(2)
        .collect()
}

/// Lowest-latency thinking setting for a control loop (upstream
/// providers/gemini.py `default_thinking`). Gemini 2.x Flash takes
/// `thinkingBudget: 0`; 3.x Flash (except 3.8) `thinkingLevel: minimal`;
/// Gemini 4 and 3.8 Flash `low`; Pro models keep their defaults.
pub fn default_thinking(model: &str) -> Option<Value> {
    // Retired model names that Google now answers with a newer model: use the
    // setting the model that actually answers takes.
    let bare = model.trim_start_matches("models/");
    let model = ROUTED.iter().find(|(old, _)| *old == bare).map(|(_, new)| *new).unwrap_or(model);
    let (mut major, mut minor) = (2u32, 0u32);
    if let Some(i) = model.find("gemini-") {
        let rest = &model[i + 7..];
        let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let mut it = num.split('.');
        if let Some(Ok(m)) = it.next().map(str::parse) {
            major = m;
            minor = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        }
    }
    if major >= 4 {
        if ["live", "image", "tts", "embedding", "decision"].iter().any(|t| model.contains(t)) {
            return None;
        }
        return Some(json!({"thinkingLevel": "low"}));
    }
    if !model.contains("flash") {
        return None;
    }
    if major < 3 {
        return Some(json!({"thinkingBudget": 0}));
    }
    if major == 3 && minor >= 8 {
        return Some(json!({"thinkingLevel": "low"}));
    }
    Some(json!({"thinkingLevel": "minimal"}))
}

pub fn env_ms(name: &str) -> Duration {
    let ms: f64 = std::env::var(name).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0.0);
    Duration::from_secs_f64(ms.max(0.0) / 1000.0)
}

#[derive(Debug, Clone)]
pub struct Msg {
    pub role: &'static str,
    pub content: String,
}

#[derive(Debug)]
pub enum Event {
    Headers,
    Text(String),
    Error(String),
}

#[derive(Debug)]
pub enum Kind {
    Fake { scripts: Vec<String>, chunk: usize, delay: Duration, first_token: Duration, calls: Cell<usize> },
    OpenAI { key: Option<String>, base: String },
    Gemini { key: Option<String>, base: String, thinking: RefCell<Option<Value>>, busy: RefCell<Option<(String, std::time::Instant)>> },
    Anthropic { key: Option<String>, base: String },
}

#[derive(Debug)]
pub struct Provider {
    pub vendor: String,
    pub model: String,
    pub name: String,
    pub kind: Kind,
}

impl Provider {
    pub fn new(spec: &str) -> Result<Provider, String> {
        let (vendor, model) = split_spec(spec);
        let name = format!("{vendor}:{model}");
        let kind = match vendor.as_str() {
            "fake" => {
                let raw = match std::env::var("FREEFALL_FAKE_SCRIPT_FILE") {
                    Ok(p) if !p.is_empty() => std::fs::read_to_string(&p)
                        .map_err(|e| format!("FREEFALL_FAKE_SCRIPT_FILE: cannot read {p} ({e})"))?,
                    _ => String::new(),
                };
                let scripts = if model == "demo" {
                    vec![demo_script(None)]
                } else if raw.trim().is_empty() {
                    vec![DEFAULT_SCRIPT.to_string()]
                } else {
                    raw.split("\n---\n").map(|p| format!("{}\n", p.trim_matches('\n'))).collect()
                };
                let model = if model.is_empty() { "scripted".to_string() } else { model.clone() };
                return Ok(Provider {
                    vendor,
                    name: format!("fake:{model}"),
                    model,
                    kind: Kind::Fake {
                        scripts,
                        chunk: 7,
                        delay: env_ms("FREEFALL_FAKE_CHUNK_MS"),
                        first_token: env_ms("FREEFALL_FAKE_TTFT_MS"),
                        calls: Cell::new(0),
                    },
                });
            }
            "openai" | "openrouter" | "deepseek" | "vercel" | "ollama" | "lmstudio" | "vllm" | "openai-compatible" => {
                let kv = if matches!(vendor.as_str(), "ollama" | "lmstudio" | "vllm") { "openai-compatible" } else { &vendor };
                Kind::OpenAI { key: api_key(kv), base: base_url(&vendor) }
            }
            "gemini" => Kind::Gemini { key: api_key("gemini"), base: base_url("gemini"), thinking: RefCell::new(default_thinking(&model)), busy: RefCell::new(None) },
            "anthropic" => Kind::Anthropic { key: api_key("anthropic"), base: base_url("anthropic") },
            "chatgpt" | "codex" => {
                return Err("provider 'chatgpt' is not available in this build (the Rust brain has no Codex CLI bridge yet)".into());
            }
            _ => return Err(format!("unknown provider vendor '{vendor}'")),
        };
        if model.is_empty() {
            return Err(format!("provider spec '{spec}' needs a model, e.g. {vendor}:<model>"));
        }
        Ok(Provider { vendor, model, name, kind })
    }

    pub fn coordinate_space(&self) -> &'static str {
        model_space(&self.model)
    }

    pub fn is_fake(&self) -> bool {
        matches!(self.kind, Kind::Fake { .. })
    }

    /// Start a reply; chunks arrive on the receiver. Dropping it cancels the request.
    pub fn stream(self: &Rc<Self>, messages: Vec<Msg>, images: Vec<FrameRef>, max_tokens: u32) -> mpsc::UnboundedReceiver<Event> {
        let (tx, rx) = mpsc::unbounded_channel();
        let me = self.clone();
        tokio::task::spawn_local(async move {
            let res = me.run(messages, images, max_tokens, &tx).await;
            if let Err(e) = res {
                let _ = tx.send(Event::Error(e));
            }
        });
        rx
    }

    /// One Gemini request on `model` with `think` (or none); a model that
    /// rejects the thinking setting with HTTP 400 gets one try without it.
    async fn gemini_once(
        &self,
        model: &str,
        payload: &Value,
        think: Option<Value>,
        key: &Option<String>,
        base: &str,
        tx: &mpsc::UnboundedSender<Event>,
    ) -> Result<(), String> {
        let mut payload = payload.clone();
        if let Some(t) = &think {
            payload["generationConfig"]["thinkingConfig"] = t.clone();
        }
        let r = sse(gemini_post(base, model, key, &payload), tx, gemini_event).await;
        match r {
            Err(e) if think.is_some() && e.starts_with("HTTP 400 from ") => {
                payload["generationConfig"].as_object_mut().map(|g| g.remove("thinkingConfig"));
                sse(gemini_post(base, model, key, &payload), tx, gemini_event).await
            }
            r => r,
        }
    }

    /// A request on the configured model. Like upstream: a model that rejects
    /// the thinking setting fails with HTTP 400 before any output; a budget it
    /// does not take gets the level form, then none, and what works is kept
    /// for this provider.
    async fn gemini_main(
        &self,
        payload: &Value,
        thinking: &RefCell<Option<Value>>,
        key: &Option<String>,
        base: &str,
        tx: &mpsc::UnboundedSender<Event>,
    ) -> Result<(), String> {
        let think = thinking.borrow().clone();
        let mut payload = payload.clone();
        if let Some(t) = &think {
            payload["generationConfig"]["thinkingConfig"] = t.clone();
        }
        let model = self.model.as_str();
        let mut first = sse(gemini_post(base, model, key, &payload), tx, gemini_event).await;
        if think.as_ref().is_some_and(|t| t.get("thinkingBudget").is_some())
            && matches!(&first, Err(e) if e.starts_with("HTTP 400 from "))
        {
            let level = json!({"thinkingLevel": "minimal"});
            payload["generationConfig"]["thinkingConfig"] = level.clone();
            first = sse(gemini_post(base, model, key, &payload), tx, gemini_event).await;
            if first.is_ok() {
                *thinking.borrow_mut() = Some(level);
            }
        }
        match first {
            Err(e) if think.is_some() && e.starts_with("HTTP 400 from ") => {
                payload["generationConfig"].as_object_mut().map(|g| g.remove("thinkingConfig"));
                let r = sse(gemini_post(base, model, key, &payload), tx, gemini_event).await;
                if r.is_ok() {
                    *thinking.borrow_mut() = None;
                }
                r
            }
            r => r,
        }
    }

    async fn run(&self, messages: Vec<Msg>, images: Vec<FrameRef>, max_tokens: u32, tx: &mpsc::UnboundedSender<Event>) -> Result<(), String> {
        match &self.kind {
            Kind::Fake { scripts, chunk, delay, first_token, calls } => {
                calls.set(calls.get() + 1);
                let idx = (calls.get() - 1).min(scripts.len() - 1);
                let mut text = scripts[idx].clone();
                if self.model == "demo" {
                    if let Some(f) = images.first() {
                        text = demo_script(Some((f.width, f.height)));
                    }
                }
                if !first_token.is_zero() {
                    tokio::time::sleep(*first_token).await;
                }
                tx.send(Event::Headers).map_err(|_| "closed")?;
                let chars: Vec<char> = text.chars().collect();
                for piece in chars.chunks(*chunk) {
                    if !delay.is_zero() {
                        tokio::time::sleep(*delay).await;
                    }
                    if tx.send(Event::Text(piece.iter().collect())).is_err() {
                        return Ok(());
                    }
                }
                Ok(())
            }
            Kind::OpenAI { key, base } => {
                let mut out: Vec<Value> = messages.iter().map(|m| json!({"role": m.role, "content": m.content})).collect();
                if !images.is_empty() {
                    if out.last().map(|m| m["role"] != "user").unwrap_or(true) {
                        out.push(json!({"role": "user", "content": ""}));
                    }
                    let last = out.last_mut().unwrap();
                    let text = last["content"].as_str().unwrap_or("").to_string();
                    let mut parts: Vec<Value> = images.iter().map(|f| json!({"type": "image_url", "image_url": {"url": data_url(f)}})).collect();
                    if !text.is_empty() {
                        parts.push(json!({"type": "text", "text": text}));
                    }
                    last["content"] = Value::Array(parts);
                }
                let mut payload = json!({
                    "model": self.model, "messages": out, "stream": true, "max_tokens": max_tokens,
                    "temperature": 0.2, "stream_options": {"include_usage": true},
                });
                if self.vendor == "ollama" {
                    payload["reasoning_effort"] = json!("none");
                    payload["think"] = json!(false);
                }
                let mut req = client().post(format!("{base}/chat/completions")).json(&payload);
                if let Some(k) = key {
                    req = req.bearer_auth(k);
                }
                sse(req, tx, |ev| {
                    if let Some(err) = ev.get("error") {
                        let msg = err.get("message").and_then(Value::as_str).map(String::from).unwrap_or_else(|| err.to_string());
                        return Err(format!("{} error: {}", self.vendor, crate::util::take(&msg, 200)));
                    }
                    let mut s = String::new();
                    for c in ev.get("choices").and_then(Value::as_array).into_iter().flatten() {
                        if let Some(t) = c.get("delta").and_then(|d| d.get("content")).and_then(Value::as_str) {
                            s += t;
                        }
                    }
                    Ok(s)
                })
                .await
            }
            Kind::Gemini { key, base, thinking, busy } => {
                let system: Vec<&str> = messages.iter().filter(|m| m.role == "system").map(|m| m.content.as_str()).collect();
                let mut contents: Vec<Value> = messages
                    .iter()
                    .filter(|m| m.role != "system")
                    .map(|m| json!({"role": if m.role == "assistant" {"model"} else {"user"}, "parts": [{"text": m.content}]}))
                    .collect();
                if !images.is_empty() {
                    if contents.last().map(|c| c["role"] != "user").unwrap_or(true) {
                        contents.push(json!({"role": "user", "parts": []}));
                    }
                    let last = contents.last_mut().unwrap();
                    let mut parts: Vec<Value> = images.iter().map(|f| json!({"inline_data": {"mime_type": "image/jpeg", "data": b64(f)}})).collect();
                    parts.extend(last["parts"].as_array().cloned().unwrap_or_default());
                    last["parts"] = Value::Array(parts);
                }
                let mut payload = json!({"contents": contents, "generationConfig": {"maxOutputTokens": max_tokens, "temperature": 0.2}});
                if !system.is_empty() {
                    payload["systemInstruction"] = json!({"parts": [{"text": system.join("\n\n")}]});
                }
                // A model that Google reports as overloaded (503) or out of quota
                // (429) fails before any output, so another try is safe: one more
                // on the same model after a short wait, then lighter models. A
                // model that stood in keeps standing in for a few minutes.
                let main = self.model.as_str();
                if let Some(m) = busy.borrow().as_ref().filter(|(_, until)| std::time::Instant::now() < *until).map(|(m, _)| m.clone()) {
                    let r = self.gemini_once(&m, &payload, default_thinking(&m), key, base, tx).await;
                    if !overloaded(&r) {
                        return r;
                    }
                }
                *busy.borrow_mut() = None;
                let mut r = self.gemini_main(&payload, thinking, key, base, tx).await;
                if overloaded(&r) {
                    tokio::time::sleep(BUSY_WAIT).await;
                    r = self.gemini_main(&payload, thinking, key, base, tx).await;
                }
                if !overloaded(&r) {
                    return r;
                }
                let why = r.as_ref().err().map(|e| e.split(' ').take(2).collect::<Vec<_>>().join(" ")).unwrap_or_default();
                for m in gemini_fallbacks(main) {
                    eprintln!("gemini: {main} is busy ({why}), trying {m}");
                    let alt = self.gemini_once(m, &payload, default_thinking(m), key, base, tx).await;
                    if alt.is_ok() {
                        eprintln!("gemini: using {m} for the next {} minutes", BUSY_HOLD.as_secs() / 60);
                        *busy.borrow_mut() = Some((m.to_string(), std::time::Instant::now() + BUSY_HOLD));
                        return alt;
                    }
                    if !overloaded(&alt) {
                        return alt;
                    }
                }
                Err(format!(
                    "Gemini is overloaded right now ({why}) and so were {}. Try again in a minute.",
                    gemini_fallbacks(main).join(" and ")
                ))
            }
            Kind::Anthropic { key, base } => {
                let system: Vec<&str> = messages.iter().filter(|m| m.role == "system").map(|m| m.content.as_str()).collect();
                let mut msgs: Vec<Value> = messages
                    .iter()
                    .filter(|m| m.role != "system")
                    .map(|m| json!({"role": m.role, "content": [{"type": "text", "text": m.content}]}))
                    .collect();
                if !images.is_empty() {
                    if msgs.last().map(|c| c["role"] != "user").unwrap_or(true) {
                        msgs.push(json!({"role": "user", "content": []}));
                    }
                    let last = msgs.last_mut().unwrap();
                    let mut parts: Vec<Value> = images.iter().map(|f| json!({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": b64(f)}})).collect();
                    parts.extend(last["content"].as_array().cloned().unwrap_or_default());
                    last["content"] = Value::Array(parts);
                }
                let mut payload = json!({"model": self.model, "messages": msgs, "max_tokens": max_tokens, "temperature": 0.2, "stream": true});
                if !system.is_empty() {
                    payload["system"] = json!(system.join("\n\n"));
                }
                let mut req = client().post(format!("{base}/messages")).header("anthropic-version", "2023-06-01").json(&payload);
                if let Some(k) = key {
                    req = req.header("x-api-key", k);
                }
                sse(req, tx, |ev| {
                    match ev.get("type").and_then(Value::as_str) {
                        Some("error") => {
                            let msg = ev.pointer("/error/message").and_then(Value::as_str).unwrap_or("error");
                            Err(format!("anthropic error: {}", crate::util::take(msg, 200)))
                        }
                        Some("content_block_delta") => Ok(ev.pointer("/delta/text").and_then(Value::as_str).unwrap_or("").to_string()),
                        _ => Ok(String::new()),
                    }
                })
                .await
            }
        }
    }
}

fn gemini_post(base: &str, model: &str, key: &Option<String>, payload: &Value) -> reqwest::RequestBuilder {
    let mut req = client().post(format!("{base}/models/{model}:streamGenerateContent?alt=sse")).json(payload);
    if let Some(k) = key {
        req = req.header("x-goog-api-key", k);
    }
    req
}

fn gemini_event(ev: &Value) -> Result<String, String> {
    if let Some(err) = ev.get("error") {
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("error");
        return Err(format!("gemini error: {}", crate::util::take(msg, 200)));
    }
    let mut s = String::new();
    for c in ev.get("candidates").and_then(Value::as_array).into_iter().flatten() {
        for p in c.pointer("/content/parts").and_then(Value::as_array).into_iter().flatten() {
            if p.get("thought") == Some(&Value::Bool(true)) {
                continue;
            }
            if let Some(t) = p.get("text").and_then(Value::as_str) {
                s += t;
            }
        }
    }
    Ok(s)
}

fn b64(f: &FrameRef) -> String {
    base64::engine::general_purpose::STANDARD.encode(f.jpeg.as_slice())
}

fn data_url(f: &FrameRef) -> String {
    format!("data:image/jpeg;base64,{}", b64(f))
}

fn client() -> reqwest::Client {
    thread_local! {
        static CLIENT: reqwest::Client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("http client");
    }
    CLIENT.with(Clone::clone)
}

async fn sse(
    req: reqwest::RequestBuilder,
    tx: &mpsc::UnboundedSender<Event>,
    mut on: impl FnMut(&Value) -> Result<String, String>,
) -> Result<(), String> {
    let resp = req.send().await.map_err(|e| format!("request failed: {}", e.without_url()))?;
    let status = resp.status();
    let host = resp.url().host_str().unwrap_or("").to_string();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let body = crate::util::squash(&body);
        return Err(format!("HTTP {} from {host}: {}", status.as_u16(), crate::util::take(&body, 200)));
    }
    tx.send(Event::Headers).map_err(|_| "closed")?;
    let mut buf: Vec<u8> = Vec::new();
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| format!("stream failed: {}", e.without_url()))?;
        buf.extend_from_slice(&chunk);
        while let Some(i) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim_start();
            if data == "[DONE]" {
                return Ok(());
            }
            let Ok(ev) = serde_json::from_str::<Value>(data) else { continue };
            let text = on(&ev)?;
            if !text.is_empty() && tx.send(Event::Text(text)).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Scrub credentials from text before it is shown or logged (a simplified
/// redact.py: key values from the environment, Bearer/Basic tokens, `key=`
/// query values and common API key shapes).
pub fn redact(text: &str) -> String {
    use std::sync::LazyLock;
    static PATTERNS: LazyLock<Vec<(regex::Regex, &'static str)>> = LazyLock::new(|| {
        vec![
            (regex::Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=\-]{6,}").unwrap(), "$1 [redacted]"),
            (regex::Regex::new(r#"(?i)((?:api[_-]?key|key|token|secret|password)"?\s*[:=]\s*"?)[^\s"',;&}]{6,}"#).unwrap(), "$1[redacted]"),
            (regex::Regex::new(r"\b(sk|rk|pk)-[A-Za-z0-9_\-]{16,}").unwrap(), "[redacted]"),
            (regex::Regex::new(r"\bAIza[0-9A-Za-z_\-]{30,}").unwrap(), "[redacted]"),
        ]
    });
    let mut out: String = crate::util::take(text, 64 * 1024).to_string();
    for (k, v) in std::env::vars() {
        let secret = ["_API_KEY", "_KEY", "_TOKEN", "_SECRET"].iter().any(|s| k.ends_with(s));
        if secret && v.len() >= 8 && out.contains(&v) {
            out = out.replace(&v, "[redacted]");
        }
    }
    for (re, rep) in PATTERNS.iter() {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn thinking_defaults_match_upstream() {
        // Retired name, now answered by gemini-3.5-flash-lite.
        assert_eq!(default_thinking("gemini-2.5-flash"), Some(json!({"thinkingLevel": "minimal"})));
        assert_eq!(default_thinking("gemini-2.5-pro"), Some(json!({"thinkingLevel": "low"})));
        assert_eq!(default_thinking("gemini-2.5-flash-lite"), Some(json!({"thinkingBudget": 0})));
        assert_eq!(default_thinking("gemini-3-flash-preview"), Some(json!({"thinkingLevel": "minimal"})));
        assert_eq!(default_thinking("gemini-3.5-flash-lite"), Some(json!({"thinkingLevel": "minimal"})));
        assert_eq!(default_thinking("gemini-3.8-flash"), Some(json!({"thinkingLevel": "low"})));
        assert_eq!(default_thinking("gemini-4-pro"), Some(json!({"thinkingLevel": "low"})));
        assert_eq!(default_thinking("gemini-4-live"), None);
        assert_eq!(default_thinking("gemini-3-pro"), None);
    }

    /// A fake Gemini endpoint that rejects any request carrying
    /// thinkingConfig with HTTP 400, and streams "ok" otherwise.
    async fn fake_gemini(seen: Rc<Cell<usize>>, reject: &'static str) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::task::spawn_local(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    let n = s.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(h) = text.find("\r\n\r\n") {
                        let len: usize = text[..h]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                            .unwrap_or(0);
                        if buf.len() >= h + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                seen.set(seen.get() + 1);
                let body = String::from_utf8_lossy(&buf).to_string();
                let busy = reject.strip_prefix("503 ").filter(|m| body.lines().next().unwrap_or("").contains(m));
                let resp = if busy.is_some() {
                    let e = r#"{"error":{"code":503,"message":"This model is currently experiencing high demand.","status":"UNAVAILABLE"}}"#;
                    format!("HTTP/1.1 503 Service Unavailable\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{e}", e.len())
                } else if !reject.starts_with("503 ") && body.contains(reject) {
                    "HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}".to_string()
                } else {
                    let ev = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]}}]}\n\n";
                    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{ev}", ev.len())
                };
                s.write_all(resp.as_bytes()).await.unwrap();
                s.shutdown().await.ok();
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gemini_drops_rejected_thinking_and_keeps_it_off() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let seen = Rc::new(Cell::new(0));
                let base = fake_gemini(seen.clone(), "thinkingConfig").await;
                let p = Rc::new(Provider {
                    vendor: "gemini".into(),
                    model: "gemini-2.5-flash-lite".into(),
                    name: "gemini:gemini-2.5-flash-lite".into(),
                    kind: Kind::Gemini { key: None, base, thinking: RefCell::new(default_thinking("gemini-2.5-flash-lite")), busy: RefCell::new(None) },
                });
                for round in 0..2 {
                    let mut rx = p.stream(vec![Msg { role: "user", content: "hi".into() }], vec![], 64);
                    let mut out = String::new();
                    while let Some(ev) = rx.recv().await {
                        match ev {
                            Event::Text(t) => out += &t,
                            Event::Error(e) => panic!("round {round}: {e}"),
                            Event::Headers => {}
                        }
                    }
                    assert_eq!(out, "ok");
                }
                // First call: budget 400, level 400, then none (3 requests);
                // the second call goes straight out without thinking.
                assert_eq!(seen.get(), 4);
                let Kind::Gemini { thinking, .. } = &p.kind else { unreachable!() };
                assert!(thinking.borrow().is_none());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gemini_falls_back_from_budget_to_level() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let seen = Rc::new(Cell::new(0));
                let base = fake_gemini(seen.clone(), "thinkingBudget").await;
                let p = Rc::new(Provider {
                    vendor: "gemini".into(),
                    model: "gemini-2.5-flash-lite".into(),
                    name: "gemini:gemini-2.5-flash-lite".into(),
                    kind: Kind::Gemini { key: None, base, thinking: RefCell::new(default_thinking("gemini-2.5-flash-lite")), busy: RefCell::new(None) },
                });
                let mut rx = p.stream(vec![Msg { role: "user", content: "hi".into() }], vec![], 64);
                let mut out = String::new();
                while let Some(ev) = rx.recv().await {
                    if let Event::Text(t) = ev {
                        out += &t;
                    }
                }
                assert_eq!(out, "ok");
                assert_eq!(seen.get(), 2);
                let Kind::Gemini { thinking, .. } = &p.kind else { unreachable!() };
                assert_eq!(*thinking.borrow(), Some(json!({"thinkingLevel": "minimal"})));
            })
            .await;
    }

    #[test]
    fn busy_models_fall_back_to_lighter_ones() {
        assert_eq!(gemini_fallbacks("gemini-3.5-flash"), ["gemini-3.5-flash-lite", "gemini-3.1-flash-lite"]);
        assert_eq!(gemini_fallbacks("gemini-2.5-flash"), ["gemini-3.6-flash", "gemini-3.1-flash-lite"]);
        assert_eq!(gemini_fallbacks("gemini-3.5-flash-lite"), ["gemini-3.6-flash", "gemini-3.1-flash-lite"]);
        assert!(overloaded(&Err("HTTP 503 from x: busy".into())));
        assert!(overloaded(&Err("HTTP 429 from x: quota".into())));
        assert!(!overloaded(&Err("HTTP 400 from x: bad".into())));
        assert!(!overloaded(&Ok(())));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gemini_busy_model_retries_then_stands_in() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let seen = Rc::new(Cell::new(0));
                let base = fake_gemini(seen.clone(), "503 /models/gemini-3.5-flash:").await;
                let p = Rc::new(Provider {
                    vendor: "gemini".into(),
                    model: "gemini-3.5-flash".into(),
                    name: "gemini:gemini-3.5-flash".into(),
                    kind: Kind::Gemini { key: None, base, thinking: RefCell::new(default_thinking("gemini-3.5-flash")), busy: RefCell::new(None) },
                });
                for round in 0..2 {
                    let mut rx = p.stream(vec![Msg { role: "user", content: "hi".into() }], vec![], 64);
                    let mut out = String::new();
                    while let Some(ev) = rx.recv().await {
                        match ev {
                            Event::Text(t) => out += &t,
                            Event::Error(e) => panic!("round {round}: {e}"),
                            Event::Headers => {}
                        }
                    }
                    assert_eq!(out, "ok");
                }
                // Busy, busy again after the wait, then the stand-in answers;
                // the next call goes straight to the stand-in.
                assert_eq!(seen.get(), 4);
                let Kind::Gemini { busy, .. } = &p.kind else { unreachable!() };
                assert_eq!(busy.borrow().as_ref().map(|(m, _)| m.as_str()), Some("gemini-3.5-flash-lite"));
            })
            .await;
    }
}
