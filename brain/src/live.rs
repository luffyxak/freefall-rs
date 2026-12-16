//! Live mode (live/*.py): one always-on realtime session that hears the user
//! and watches the screen; its function calls become Freefall line commands.
//!
//! ```text
//!     mic PCM ──────────────┐
//!     screen frames (≤fps) ─┼─> Backend (Gemini Live, or the scripted fake)
//!                           │         │ tool calls          │ transcripts, audio
//!                           │         v                     v
//!                           │   act / find / check / say / draw / task -> client
//!                           │     │      │      │            └─ delegate -> planner
//!                           │     │      │      └─ verifier (grounder model, fake decider)
//!                           │     │      └─ resolver: AX tree -> grounding model
//!                           │     └─ Session::live_act -> safety gate -> computer.commands
//! ```
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::Message as Ws;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::commands::{POINTER, Parsed, grid_to_frame, parse_line, verb_alias};
use crate::decide::Decider;
use crate::frame::{Frame, FrameRef};
use crate::provider::{Event as PEvent, Msg, Provider, api_key, key_vendor, split_spec};
use crate::session::{Fault, Session};
use crate::util::{repr, take};

pub const DEFAULT_LIVE: &str = "gemini-live:gemini-4-live";
const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const HANDLE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
const RAW_TOLERANCE_PX: f64 = 16.0;
const AX_POLL_S: f64 = 0.25;
const KEEPALIVE_S: f64 = 60.0;
const IDLE_GAP_S: f64 = 3.0;
const BUSY_HOLD_S: f64 = 4.0;

fn platform_words() -> (&'static str, &'static str) {
    if cfg!(windows) { ("Windows PC", "ctrl") } else { ("Mac", "cmd") }
}

pub fn live_prompt() -> String {
    let (machine, key) = platform_words();
    format!(
        r#"You are Freefall, a voice and screen assistant on the user's {machine}. You hear the user live and see their screen as a video (about one frame per second; the newest frame is the current screen).

Act with tools as soon as the request is clear, even mid-sentence; harmless steps need no permission. Keep spoken replies to a few words and never read out coordinates.

Tools:
- act(lines): run Freefall command lines in order, one per item:
    click @"target"    double @"target"    move @"target"    scroll @"target" 0 5
    type "text"        press enter         press {key}+a       wait 300
  @"target" is a short description of a visible element ("search field", "Search button", "second result"); Freefall locates it. A ref from find (@t1) also works. Never write pixel coordinates.
  To fill a field: click @"the field", then type "text", then press enter if it should submit.
- find(target): check whether an element exists and where; returns a ref like t1.
- check(question): yes/no question about the current screen, answered by a fast verifier. Use it to confirm an outcome instead of guessing.
- say(text): show a short message on screen (for things the user must read).
- draw(lines): draw on the user's screen to show where, never acting, one line per item:
    circle @"target" 30    step 1 @"target" "Type here"    label @"target" "This one"    arrow 40 40 @"target"
    answer "a written answer with details"    clear
  @"target" becomes the target's centre. Drawings fade after a few seconds; Esc clears them.
- task(op, text): op "delegate" hands long or multi-app jobs to the planner (it works while you keep talking; you get a note when it ends), "add" notes a task for later, "status" lists tasks, "stop" stops the delegated job.

If a tool fails, fix it or tell the user in a few words. If the user corrects you, follow the correction. Spelled letters ("J E V") mean that exact word."#
    )
}

/// (name, description, JSON schema) of each Live tool.
pub fn tools() -> Vec<(&'static str, &'static str, Value)> {
    let lines = json!({
        "type": "object",
        "properties": {"lines": {"type": "array", "items": {"type": "string"}, "description": "One command per item."}},
        "required": ["lines"],
    });
    vec![
        (
            "act",
            "Run Freefall command lines in order (click @\"target\", type \"text\", press KEY, scroll, wait). Use @\"description\" or a find ref instead of coordinates.",
            lines,
        ),
        (
            "find",
            "Locate a visible UI element by description. Returns a ref (t1, t2...) for act, or found=false.",
            json!({"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]}),
        ),
        (
            "check",
            "Ask a fast verifier a yes/no question about the current screen, e.g. 'Does the result list show Jev?'.",
            json!({"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]}),
        ),
        (
            "say",
            "Show a short message to the user on screen.",
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
        ),
        (
            "draw",
            "Draw on the user's screen to show where (circle, arrow, step badge, label, answer card, clear). Never acts. Use @\"description\" for a place.",
            json!({
                "type": "object",
                "properties": {"lines": {"type": "array", "items": {"type": "string"}, "description": "One draw line per item."}},
                "required": ["lines"],
            }),
        ),
        (
            "task",
            "Task list and delegation. op: delegate (planner runs a long job in the background), add, status, stop.",
            json!({
                "type": "object",
                "properties": {"op": {"type": "string", "enum": ["delegate", "add", "status", "stop"]}, "text": {"type": "string"}},
                "required": ["op"],
            }),
        ),
    ]
}

// ------------------------------------------------------------------ usage
/// $ per 1M tokens (paid tier): in_text, in_audio, in_image, out_text, out_audio.
pub fn prices(model: &str) -> Option<[f64; 5]> {
    Some(match model {
        "gemini-4-live" => [0.75, 3.00, 1.00, 4.50, 12.00],
        "gemini-3.5-flash-lite" => [0.30, 0.30, 0.30, 2.50, 2.50],
        "gemini-3.1-flash-lite" => [0.25, 0.50, 0.25, 1.50, 1.50],
        _ => return None,
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Usage {
    pub in_text: u64,
    pub in_audio: u64,
    pub in_image: u64,
    pub out_text: u64,
    pub out_audio: u64,
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        self.in_text += o.in_text;
        self.in_audio += o.in_audio;
        self.in_image += o.in_image;
        self.out_text += o.out_text;
        self.out_audio += o.out_audio;
    }
    pub fn cost(&self, model: &str) -> f64 {
        let Some(p) = prices(model) else { return 0.0 };
        let n = [self.in_text, self.in_audio, self.in_image, self.out_text, self.out_audio];
        n.iter().zip(p).map(|(n, p)| *n as f64 * p).sum::<f64>() / 1e6
    }
}

/// `usageMetadata` -> Usage. Each turn bills the whole context window.
pub fn usage_from(meta: &Map<String, Value>) -> Usage {
    let mut u = Usage::default();
    let n = |d: &Value, k: &str| d.get(k).and_then(Value::as_u64).unwrap_or(0);
    let prompt = meta.get("promptTokensDetails").and_then(Value::as_array).filter(|a| !a.is_empty());
    match prompt {
        Some(rows) => {
            for d in rows {
                let c = n(d, "tokenCount");
                match d.get("modality").and_then(Value::as_str) {
                    Some("AUDIO") => u.in_audio += c,
                    Some("IMAGE") | Some("VIDEO") => u.in_image += c,
                    _ => u.in_text += c,
                }
            }
        }
        None => u.in_text += meta.get("promptTokenCount").and_then(Value::as_u64).unwrap_or(0),
    }
    let resp = meta.get("responseTokensDetails").and_then(Value::as_array).filter(|a| !a.is_empty());
    match resp {
        Some(rows) => {
            for d in rows {
                let c = n(d, "tokenCount");
                if d.get("modality").and_then(Value::as_str) == Some("AUDIO") {
                    u.out_audio += c;
                } else {
                    u.out_text += c;
                }
            }
        }
        None => u.out_text += meta.get("responseTokenCount").and_then(Value::as_u64).unwrap_or(0),
    }
    u.out_text += meta.get("thoughtsTokenCount").and_then(Value::as_u64).unwrap_or(0);
    u
}

// ------------------------------------------------------------------ audio
/// Cheap energy check on PCM16LE (RMS over full scale) of the first 100 ms.
pub fn voiced(pcm: &[u8]) -> bool {
    let n = (pcm.len() / 2).min(2400);
    if n == 0 {
        return false;
    }
    let (mut sum, mut count) = (0.0f64, 0usize);
    let mut i = 0;
    while i < n {
        let x = i16::from_le_bytes([pcm[2 * i], pcm[2 * i + 1]]) as f64;
        sum += x * x;
        count += 1;
        i += 4;
    }
    (sum / count as f64).sqrt() / 32768.0 > 0.01
}

/// Linear resample of mono PCM16LE. Cheap and good enough for speech.
pub fn resample_pcm16(pcm: &[u8], src: u32, dst: u32) -> Vec<u8> {
    if src == dst || pcm.is_empty() {
        return pcm.to_vec();
    }
    let a: Vec<i16> = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    let n = a.len();
    if n == 0 {
        return Vec::new();
    }
    let m = ((n as f64 * dst as f64 / src as f64) as usize).max(1);
    let ratio = src as f64 / dst as f64;
    let mut out = Vec::with_capacity(2 * m);
    for i in 0..m {
        let x = i as f64 * ratio;
        let j = x as usize;
        let f = x - j as f64;
        let s0 = if j < n { a[j] } else { a[n - 1] } as f64;
        let s1 = if j + 1 < n { a[j + 1] as f64 } else { s0 };
        out.extend_from_slice(&((s0 + (s1 - s0) * f) as i16).to_le_bytes());
    }
    out
}

// ----------------------------------------------------------------- events
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    TranscriptIn { text: String, finished: bool },
    TranscriptOut(String),
    AudioOut(Vec<u8>),
    ToolCall { id: String, name: String, args: Value },
    ToolCancel(Vec<String>),
    Interrupted,
    Activity(bool),
    TurnComplete,
    Usage(Usage),
    Error(String),
    Closed,
}

pub type Events = mpsc::UnboundedReceiver<LiveEvent>;
type Tx = mpsc::UnboundedSender<LiveEvent>;

/// Events of one Gemini Live server message, in order (live/gemini.py events()).
pub fn gemini_events(msg: &Value) -> Vec<LiveEvent> {
    let mut out = Vec::new();
    if let Some(err) = msg.get("error") {
        let s = err.get("status").or_else(|| err.get("code")).map(value_text).unwrap_or_else(|| "error".into());
        out.push(LiveEvent::Error(s));
        return out;
    }
    if let Some(calls) = msg.get("toolCall").and_then(|c| c.get("functionCalls")).and_then(Value::as_array) {
        for fc in calls {
            out.push(LiveEvent::ToolCall {
                id: fc.get("id").map(value_text).unwrap_or_default(),
                name: fc.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                args: fc.get("args").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({})),
            });
        }
    }
    let cancel = msg.get("toolCallCancellation").or_else(|| msg.get("tool_call_cancellation"));
    if let Some(ids) = cancel.and_then(|c| c.get("ids")).and_then(Value::as_array) {
        let ids: Vec<String> = ids.iter().map(value_text).collect();
        if !ids.is_empty() {
            out.push(LiveEvent::ToolCancel(ids));
        }
    }
    if let Some(va) = msg.get("voiceActivity").filter(|v| v.is_object()) {
        out.push(LiveEvent::Activity(va.get("type").and_then(Value::as_str) == Some("ACTIVITY_START")));
    }
    if let Some(sc) = msg.get("serverContent").filter(|v| v.is_object()) {
        if let Some(tx) = sc.get("inputTranscription") {
            if let Some(t) = tx.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                let finished = tx.get("finished").and_then(Value::as_bool).unwrap_or(false);
                out.push(LiveEvent::TranscriptIn { text: t.into(), finished });
            }
        }
        // Text riding on the interrupted message is the tail of the reply just cut off.
        let interrupted = sc.get("interrupted").and_then(Value::as_bool).unwrap_or(false);
        if interrupted {
            out.push(LiveEvent::Interrupted);
        }
        if let Some(parts) = sc.get("modelTurn").and_then(|t| t.get("parts")).and_then(Value::as_array) {
            for p in parts {
                if !p.is_object() || p.get("thought").and_then(Value::as_bool).unwrap_or(false) {
                    continue;
                }
                if let Some(d) = p.get("inlineData").and_then(|i| i.get("data")).and_then(Value::as_str) {
                    if let Ok(b) = base64::engine::general_purpose::STANDARD.decode(d) {
                        if !b.is_empty() {
                            out.push(LiveEvent::AudioOut(b));
                        }
                    }
                }
                if let Some(t) = p.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    if !interrupted {
                        out.push(LiveEvent::TranscriptOut(t.into()));
                    }
                }
            }
        }
        if let Some(t) = sc.get("outputTranscription").and_then(|o| o.get("text")).and_then(Value::as_str) {
            if !t.is_empty() && !interrupted {
                out.push(LiveEvent::TranscriptOut(t.into()));
            }
        }
        if sc.get("turnComplete").and_then(Value::as_bool).unwrap_or(false)
            && sc.get("interactionStatus").and_then(Value::as_str) != Some("IN_PROGRESS")
        {
            out.push(LiveEvent::TurnComplete);
        }
    }
    if let Some(meta) = msg.get("usageMetadata").and_then(Value::as_object) {
        out.push(LiveEvent::Usage(usage_from(meta)));
    }
    out
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------- backends
pub enum Backend {
    Fake(FakeLive),
    Gemini(Rc<GeminiLive>),
}

impl Backend {
    pub fn name(&self) -> String {
        match self {
            Backend::Fake(f) => format!("fake:{}", f.model),
            Backend::Gemini(g) => format!("gemini-live:{}", g.model),
        }
    }
    pub fn model(&self) -> String {
        match self {
            Backend::Fake(f) => f.model.clone(),
            Backend::Gemini(g) => g.model.clone(),
        }
    }
    pub fn max_fps(&self) -> f64 {
        1.0
    }
    pub fn scripted(&self) -> bool {
        matches!(self, Backend::Fake(_))
    }
    /// Seconds since anything was last sent (the server closes an idle socket at 120 s).
    pub fn idle_s(&self) -> f64 {
        match self {
            Backend::Fake(_) => 0.0,
            Backend::Gemini(g) => g.last_send.get().map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
        }
    }
    pub async fn connect(&self, system: &str) -> Result<(), String> {
        match self {
            Backend::Fake(_) => Ok(()),
            Backend::Gemini(g) => g.connect(system).await,
        }
    }
    pub async fn send_audio(&self, pcm: &[u8], rate: u32) -> Result<(), String> {
        match self {
            Backend::Fake(f) => {
                f.audio(pcm, rate);
                Ok(())
            }
            Backend::Gemini(g) => g.send_audio(&resample_pcm16(pcm, rate, 16_000)).await,
        }
    }
    pub async fn send_frame(&self, frame: &Frame) -> Result<bool, String> {
        match self {
            Backend::Fake(f) => {
                f.frames_sent.set(f.frames_sent.get() + 1);
                Ok(true)
            }
            Backend::Gemini(g) => g.send_frame(frame).await,
        }
    }
    pub async fn send_text(&self, text: &str) -> Result<(), String> {
        match self {
            Backend::Fake(f) => {
                f.emit(LiveEvent::TranscriptOut("ok".into()));
                f.emit(LiveEvent::TurnComplete);
                Ok(())
            }
            Backend::Gemini(g) => g.send_json(json!({"realtimeInput": {"text": text}})).await,
        }
    }
    pub async fn send_tool_result(&self, id: &str, name: &str, result: &Value) -> Result<(), String> {
        match self {
            Backend::Fake(f) => {
                f.results.borrow_mut().push((name.to_string(), result.clone()));
                f.emit(LiveEvent::Usage(Usage::default()));
                Ok(())
            }
            Backend::Gemini(g) => {
                g.send_json(json!({"toolResponse": {"functionResponses": [{"id": id, "name": name, "response": result}]}}))
                    .await
            }
        }
    }
    pub async fn close(&self) {
        match self {
            Backend::Fake(f) => f.emit(LiveEvent::Closed),
            Backend::Gemini(g) => g.close().await,
        }
    }
}

/// `fake:fixture`: a scripted live model for tests (live/fake.py). It listens
/// to the audio it is sent (energy VAD); when an utterance ends it calls the
/// next scripted tools. Everything around it is real.
pub struct FakeLive {
    pub model: String,
    tx: Tx,
    silence_s: f64,
    script: Vec<Vec<(&'static str, Value)>>,
    speaking: Cell<bool>,
    quiet_s: Cell<f64>,
    utterance: Cell<usize>,
    calls: Cell<usize>,
    pub results: RefCell<Vec<(String, Value)>>,
    pub frames_sent: Cell<u64>,
}

pub fn fixture_script() -> Vec<Vec<(&'static str, Value)>> {
    vec![
        vec![("act", json!({"lines": ["click @\"search field\"", "type \"Jev\"", "press enter"]}))],
        vec![
            ("act", json!({"lines": ["click @\"second result\""]})),
            ("check", json!({"question": "Is the second result opened?"})),
        ],
    ]
}

impl FakeLive {
    fn emit(&self, ev: LiveEvent) {
        let _ = self.tx.send(ev);
    }
    fn audio(&self, pcm: &[u8], rate: u32) {
        let dur = pcm.len() as f64 / 2.0 / rate as f64;
        if voiced(pcm) {
            if !self.speaking.get() {
                self.speaking.set(true);
                self.emit(LiveEvent::Activity(true));
            }
            self.quiet_s.set(0.0);
            return;
        }
        if !self.speaking.get() {
            return;
        }
        self.quiet_s.set(self.quiet_s.get() + dur);
        if self.quiet_s.get() >= self.silence_s {
            self.speaking.set(false);
            self.emit(LiveEvent::Activity(false));
            let n = self.utterance.get();
            self.emit(LiveEvent::TranscriptIn { text: format!("(utterance {})", n + 1), finished: true });
            if let Some(calls) = self.script.get(n) {
                for (name, args) in calls {
                    self.calls.set(self.calls.get() + 1);
                    self.emit(LiveEvent::ToolCall {
                        id: format!("call_{}", self.calls.get()),
                        name: name.to_string(),
                        args: args.clone(),
                    });
                }
                self.emit(LiveEvent::TurnComplete);
            }
            self.utterance.set(n + 1);
        }
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsSink = SplitSink<WsStream, Ws>;
type WsRead = SplitStream<WsStream>;

/// One Gemini Live session (live/gemini.py + providers/gemini_live.py): mic
/// audio and screen frames in over `realtimeInput`, function calls out as
/// `toolCall`. Keeps going past the socket's time limit with the session
/// resumption handle (goAway or a dropped socket) and past the audio+video
/// context cap with sliding-window compression.
pub struct GeminiLive {
    pub model: String,
    key: String,
    url: String,
    silence_ms: Option<u32>,
    system: RefCell<String>,
    sink: tokio::sync::Mutex<Option<WsSink>>,
    handle: RefCell<Option<(String, Instant)>>,
    go_away: Cell<bool>,
    closed: Cell<bool>,
    pub reconnects: Cell<u32>,
    last_send: Cell<Option<Instant>>,
    last_frame: Cell<Option<Instant>>,
    reader: RefCell<Option<AbortHandle>>,
    tx: Tx,
}

/// The BidiGenerateContent WebSocket URL for a Gemini REST base URL.
pub fn gemini_ws_url(base: &str) -> String {
    let base = if base.is_empty() { GEMINI_BASE } else { base };
    let Ok(u) = url::Url::parse(base) else { return gemini_ws_url(GEMINI_BASE) };
    if matches!(u.scheme(), "ws" | "wss") && u.path().contains("BidiGenerateContent") {
        return base.to_string();
    }
    let scheme = if matches!(u.scheme(), "http" | "ws") { "ws" } else { "wss" };
    let host = match (u.host_str(), u.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => "generativelanguage.googleapis.com".into(),
    };
    let version = u.path_segments().and_then(|mut s| s.find(|x| !x.is_empty())).filter(|s| s.starts_with('v')).unwrap_or("v1beta");
    format!("{scheme}://{host}/ws/google.ai.generativelanguage.{version}.GenerativeService.BidiGenerateContent")
}

/// The `setup` message (providers/gemini_live.py build_setup_message with the
/// settings live/gemini.py uses).
pub fn gemini_setup(model: &str, system: &str, silence_ms: Option<u32>, handle: Option<&str>) -> Value {
    let decls: Vec<Value> = tools()
        .into_iter()
        .map(|(name, description, parameters)| json!({"name": name, "description": description, "parameters": parameters}))
        .collect();
    let mut aad = Map::new();
    if let Some(ms) = silence_ms {
        aad.insert("silenceDurationMs".into(), json!(ms));
    }
    let mut rt = json!({"activityHandling": "START_OF_ACTIVITY_INTERRUPTS"});
    if !aad.is_empty() {
        rt["automaticActivityDetection"] = Value::Object(aad);
    }
    let mut resumption = Map::new();
    if let Some(h) = handle {
        resumption.insert("handle".into(), json!(h));
    }
    let model = if model.starts_with("models/") { model.to_string() } else { format!("models/{model}") };
    json!({"setup": {
        "model": model,
        "generationConfig": {"responseModalities": ["AUDIO"], "mediaResolution": "MEDIA_RESOLUTION_LOW"},
        "systemInstruction": {"parts": [{"text": system}]},
        "tools": [{"functionDeclarations": decls}],
        "outputAudioTranscription": {},
        "inputAudioTranscription": {},
        "realtimeInputConfig": rt,
        "contextWindowCompression": {"slidingWindow": {}},
        "sessionResumption": resumption,
    }})
}

fn loopback(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The HTTP proxy to tunnel through (HTTPS_PROXY / ALL_PROXY), never for a loopback host.
fn proxy_for(host: &str) -> Option<url::Url> {
    if loopback(host) {
        return None;
    }
    let get = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    if let Some(no) = get("NO_PROXY").or_else(|| get("no_proxy")) {
        if no.split(',').map(str::trim).any(|d| d == "*" || (!d.is_empty() && host.ends_with(d.trim_start_matches('.')))) {
            return None;
        }
    }
    let raw = get("HTTPS_PROXY").or_else(|| get("https_proxy")).or_else(|| get("ALL_PROXY")).or_else(|| get("all_proxy"))?;
    let raw = if raw.contains("://") { raw } else { format!("http://{raw}") };
    url::Url::parse(&raw).ok().filter(|u| u.scheme() == "http")
}

async fn tcp_to(host: &str, port: u16) -> Result<TcpStream, String> {
    let Some(proxy) = proxy_for(host) else {
        return TcpStream::connect((host, port)).await.map_err(|e| format!("cannot reach {host}: {e}"));
    };
    let ph = proxy.host_str().unwrap_or("").to_string();
    let pp = proxy.port_or_known_default().unwrap_or(80);
    let mut s = TcpStream::connect((ph.as_str(), pp)).await.map_err(|e| format!("cannot reach the proxy: {e}"))?;
    let mut req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if !proxy.username().is_empty() {
        let user = percent_encoding::percent_decode_str(proxy.username()).decode_utf8_lossy().to_string();
        let pass = percent_encoding::percent_decode_str(proxy.password().unwrap_or("")).decode_utf8_lossy().to_string();
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.map_err(|e| format!("proxy: {e}"))?;
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 || s.read(&mut b).await.map_err(|e| format!("proxy: {e}"))? == 0 {
            return Err("the proxy closed the connection".into());
        }
        head.push(b[0]);
    }
    let status = String::from_utf8_lossy(&head);
    let code = status.split_whitespace().nth(1).unwrap_or("");
    if code != "200" {
        return Err(format!("the proxy refused the connection (HTTP {code})"));
    }
    Ok(s)
}

impl GeminiLive {
    pub fn new(model: &str, key: String, base: &str, silence_ms: Option<u32>, tx: Tx) -> GeminiLive {
        GeminiLive {
            model: model.trim_start_matches("models/").to_string(),
            key,
            url: gemini_ws_url(base),
            silence_ms,
            system: RefCell::default(),
            sink: tokio::sync::Mutex::new(None),
            handle: RefCell::new(None),
            go_away: Cell::new(false),
            closed: Cell::new(false),
            reconnects: Cell::new(0),
            last_send: Cell::new(None),
            last_frame: Cell::new(None),
            reader: RefCell::new(None),
            tx,
        }
    }

    fn valid_handle(&self) -> Option<String> {
        self.handle.borrow().as_ref().filter(|(_, at)| at.elapsed() < HANDLE_TTL).map(|(h, _)| h.clone())
    }

    fn scrub(&self, text: &str) -> String {
        let t = if self.key.is_empty() { text.to_string() } else { text.replace(&self.key, "***") };
        crate::provider::redact(&t)
    }

    fn control(&self, msg: &Value) {
        let update = msg.get("sessionResumptionUpdate").or_else(|| msg.get("session_resumption_update"));
        if let Some(h) = update.and_then(|u| u.get("newHandle").or_else(|| u.get("new_handle"))).and_then(Value::as_str) {
            if !h.is_empty() {
                *self.handle.borrow_mut() = Some((h.to_string(), Instant::now()));
            }
        }
        if msg.get("goAway").or_else(|| msg.get("go_away")).is_some_and(Value::is_object) {
            self.go_away.set(true);
        }
    }

    /// Open the socket, send `setup`, wait for `setupComplete`; the read half is returned.
    async fn open(&self) -> Result<WsRead, String> {
        let u = url::Url::parse(&self.url).map_err(|_| "invalid Gemini Live URL".to_string())?;
        let host = u.host_str().ok_or("invalid Gemini Live URL")?.to_string();
        let port = u.port_or_known_default().unwrap_or(443);
        let mut req = self.url.as_str().into_client_request().map_err(|e| format!("Gemini Live: {e}"))?;
        req.headers_mut().insert("x-goog-api-key", self.key.parse().map_err(|_| "invalid Gemini API key".to_string())?);
        let connect = async {
            let tcp = tcp_to(&host, port).await?;
            let (ws, _) = tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None)
                .await
                .map_err(|e| self.scrub(&format!("Gemini Live connect failed: {e}")))?;
            Ok::<_, String>(ws)
        };
        let ws = tokio::time::timeout(Duration::from_secs(20), connect)
            .await
            .map_err(|_| "Gemini Live connect timed out".to_string())??;
        let (mut sink, mut stream) = ws.split();
        let setup = gemini_setup(&self.model, &self.system.borrow(), self.silence_ms, self.valid_handle().as_deref());
        sink.send(Ws::text(setup.to_string())).await.map_err(|e| format!("Gemini Live: {e}"))?;
        self.last_send.set(Some(Instant::now()));
        let deadline = tokio::time::Instant::now() + SETUP_TIMEOUT;
        loop {
            let next = tokio::time::timeout_at(deadline, stream.next()).await.map_err(|_| "Gemini Live setup timed out".to_string())?;
            let raw = match next {
                Some(Ok(Ws::Text(t))) => t.to_string(),
                Some(Ok(Ws::Binary(b))) => String::from_utf8_lossy(&b).to_string(),
                Some(Ok(Ws::Close(f))) => return Err(self.closed_error(f.as_ref())),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(self.scrub(&format!("Gemini Live WebSocket closed ({e})"))),
                None => return Err("Gemini Live WebSocket closed (code=1006)".into()),
            };
            let msg: Value = serde_json::from_str(&raw).map_err(|_| "Gemini Live sent invalid JSON".to_string())?;
            self.control(&msg);
            if let Some(err) = msg.get("error") {
                let st = err.get("status").or_else(|| err.get("code")).map(value_text).unwrap_or_else(|| "unknown".into());
                let detail = err.get("message").map(value_text).unwrap_or_default();
                return Err(plain_live_error(&self.scrub(&format!("Gemini Live setup error: {st} {detail}"))));
            }
            if msg.get("setupComplete").is_some() || msg.get("setup_complete").is_some() {
                break;
            }
        }
        *self.sink.lock().await = Some(sink);
        Ok(stream)
    }

    fn closed_error(&self, f: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> String {
        plain_live_error(&self.closed_raw(f))
    }

    fn closed_raw(&self, f: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> String {
        match f {
            Some(f) if !f.reason.trim().is_empty() => {
                self.scrub(&format!("Gemini Live WebSocket closed (code={}, reason={})", u16::from(f.code), f.reason.trim()))
            }
            Some(f) => format!("Gemini Live WebSocket closed (code={})", u16::from(f.code)),
            None => "Gemini Live WebSocket closed (code=1006)".into(),
        }
    }

    pub async fn connect(self: &Rc<Self>, system: &str) -> Result<(), String> {
        if self.key.is_empty() {
            return Err("no Gemini API key (set GEMINI_API_KEY, or add it with `freefall setup`)".into());
        }
        *self.system.borrow_mut() = system.to_string();
        self.closed.set(false);
        let stream = self.open().await?;
        let me = self.clone();
        let h = tokio::task::spawn_local(async move { me.read(stream).await });
        *self.reader.borrow_mut() = Some(h.abort_handle());
        Ok(())
    }

    /// New socket with the resumption handle.
    async fn rotate(&self) -> Result<WsRead, String> {
        if let Some(mut s) = self.sink.lock().await.take() {
            let _ = s.close().await;
        }
        self.reconnects.set(self.reconnects.get() + 1);
        self.go_away.set(false);
        self.open().await
    }

    async fn read(self: Rc<Self>, mut stream: WsRead) {
        loop {
            if self.go_away.get() && self.valid_handle().is_some() {
                match self.rotate().await {
                    Ok(s) => stream = s,
                    Err(e) => return self.end(format!("Gemini Live WebSocket rotation failed: {e}")),
                }
            }
            let raw = match stream.next().await {
                Some(Ok(Ws::Text(t))) => t.to_string(),
                Some(Ok(Ws::Binary(b))) => String::from_utf8_lossy(&b).to_string(),
                Some(Ok(Ws::Close(f))) => {
                    let why = self.closed_error(f.as_ref());
                    match self.resume().await {
                        Some(s) => {
                            stream = s;
                            continue;
                        }
                        None => return self.end(why),
                    }
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    let why = self.scrub(&format!("Gemini Live WebSocket closed ({e})"));
                    match self.resume().await {
                        Some(s) => {
                            stream = s;
                            continue;
                        }
                        None => return self.end(why),
                    }
                }
                None => match self.resume().await {
                    Some(s) => {
                        stream = s;
                        continue;
                    }
                    None => return self.end("Gemini Live WebSocket closed (code=1006)".into()),
                },
            };
            let Ok(msg) = serde_json::from_str::<Value>(&raw) else { continue };
            if !msg.is_object() {
                continue;
            }
            self.control(&msg);
            for ev in gemini_events(&msg) {
                let _ = self.tx.send(ev);
            }
        }
    }

    async fn resume(&self) -> Option<WsRead> {
        if self.closed.get() || self.valid_handle().is_none() {
            return None;
        }
        self.rotate().await.ok()
    }

    fn end(&self, why: String) {
        if !self.closed.get() {
            let _ = self.tx.send(LiveEvent::Error(why));
        }
        let _ = self.tx.send(LiveEvent::Closed);
    }

    pub async fn send_json(&self, payload: Value) -> Result<(), String> {
        if self.sink.lock().await.is_none() && !self.closed.get() {
            // A socket rotation (goAway or drop) is in progress: wait for it.
            for _ in 0..50 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if self.closed.get() || self.sink.lock().await.is_some() {
                    break;
                }
            }
        }
        let mut guard = self.sink.lock().await;
        let sink = guard.as_mut().ok_or("Gemini Live WebSocket is not connected")?;
        sink.send(Ws::text(payload.to_string())).await.map_err(|e| self.scrub(&format!("Gemini Live send: {e}")))?;
        self.last_send.set(Some(Instant::now()));
        Ok(())
    }

    pub async fn send_audio(&self, pcm16k: &[u8]) -> Result<(), String> {
        if pcm16k.is_empty() {
            return Ok(());
        }
        let data = base64::engine::general_purpose::STANDARD.encode(pcm16k);
        self.send_json(json!({"realtimeInput": {"audio": {"mimeType": "audio/pcm;rate=16000", "data": data}}})).await
    }

    /// A JPEG frame, at most one per second (the Live API's video cap): false when dropped.
    pub async fn send_frame(&self, frame: &Frame) -> Result<bool, String> {
        if self.last_frame.get().is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return Ok(false);
        }
        self.last_frame.set(Some(Instant::now()));
        let data = base64::engine::general_purpose::STANDARD.encode(frame.jpeg.as_slice());
        self.send_json(json!({"realtimeInput": {"video": {"mimeType": "image/jpeg", "data": data}}})).await?;
        Ok(true)
    }

    pub async fn close(&self) {
        self.closed.set(true);
        if let Some(h) = self.reader.borrow_mut().take() {
            h.abort();
        }
        if let Some(mut s) = self.sink.lock().await.take() {
            let _ = s.close().await;
        }
    }
}

/// A backend for a live spec, and the receiver its events arrive on.
pub fn make_backend(spec: &str, silence_ms: u32) -> Result<(Backend, Events), String> {
    let (vendor, model) = split_spec(if spec.trim().is_empty() { DEFAULT_LIVE } else { spec });
    let (tx, rx) = mpsc::unbounded_channel();
    let b = match vendor.as_str() {
        "gemini-live" | "gemini" => {
            let model = if model.is_empty() { "gemini-4-live".to_string() } else { model };
            let key = api_key("gemini").unwrap_or_default();
            Backend::Gemini(Rc::new(GeminiLive::new(&model, key, &crate::provider::base_url("gemini"), Some(silence_ms), tx)))
        }
        "fake" => {
            let model = if model.is_empty() { "fixture".to_string() } else { model };
            Backend::Fake(FakeLive {
                model,
                tx,
                silence_s: silence_ms as f64 / 1000.0,
                script: fixture_script(),
                speaking: Cell::new(false),
                quiet_s: Cell::new(0.0),
                utterance: Cell::new(0),
                calls: Cell::new(0),
                results: RefCell::default(),
                frames_sent: Cell::new(0),
            })
        }
        "openai-realtime" | "realtime" | "openai" | "qwen" | "qwen-omni" | "dashscope" => {
            return Err(format!("live provider {vendor:?} is not in the Rust brain yet; use gemini-live:gemini-4-live"));
        }
        _ => return Err(format!("unknown live provider {vendor:?}; known: fake, gemini, gemini-live")),
    };
    Ok((b, rx))
}

// ---------------------------------------------------------------- resolver
const TEXT_ROLES: &[&str] = &["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"];
const BUTTON_ROLES: &[&str] =
    &["AXButton", "AXMenuButton", "AXPopUpButton", "AXLink", "AXCheckBox", "AXRadioButton", "AXTab", "AXMenuItem"];

fn role_words(w: &str) -> Option<&'static [&'static str]> {
    Some(match w {
        "field" | "box" | "input" | "textbox" | "searchbox" | "bar" => TEXT_ROLES,
        "button" => BUTTON_ROLES,
        "link" => &["AXLink"],
        "checkbox" => &["AXCheckBox"],
        "tab" => &["AXTab", "AXRadioButton"],
        "menu" => &["AXMenuItem", "AXMenuButton", "AXPopUpButton", "AXMenuBarItem"],
        _ => return None,
    })
}

fn ordinal(w: &str) -> Option<i64> {
    Some(match w {
        "first" | "1st" => 1,
        "second" | "2nd" => 2,
        "third" | "3rd" => 3,
        "fourth" | "4th" => 4,
        "fifth" | "5th" => 5,
        "sixth" | "6th" => 6,
        "seventh" => 7,
        "eighth" => 8,
        "ninth" => 9,
        "tenth" => 10,
        "last" => -1,
        _ => return None,
    })
}

const STOP: &[&str] = &[
    "the", "a", "an", "on", "in", "of", "to", "at", "for", "please", "that", "this", "it", "one", "item", "element",
    "named", "called", "labeled", "with", "list", "page", "screen", "window", "click", "open", "press", "tap",
];

fn interactive(role: &str) -> bool {
    TEXT_ROLES.contains(&role)
        || BUTTON_ROLES.contains(&role)
        || matches!(role, "AXCell" | "AXRow" | "AXMenuBarItem" | "AXDisclosureTriangle" | "AXImage" | "AXStaticText")
}

pub fn words(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut flush = |cur: &mut String| {
        if !cur.is_empty() {
            let n = cur.chars().count();
            let w = if n > 3 && cur.ends_with('s') && !cur.ends_with("ss") { cur[..cur.len() - 1].to_string() } else { cur.clone() };
            out.push(w);
            cur.clear();
        }
    };
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            cur.push(c);
        } else {
            flush(&mut cur);
        }
    }
    flush(&mut cur);
    out
}

/// Python `str(v or "")`.
fn py_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn num(c: &Value, k: &str, default: f64) -> f64 {
    match c.get(k) {
        None => default,
        Some(v) => v.as_f64().unwrap_or(0.0),
    }
}

fn candidate_text(c: &Value) -> String {
    ["title", "label", "placeholder", "id", "value"].iter().map(|k| py_text(c.get(*k))).collect::<Vec<_>>().join(" ")
}

pub fn describe_candidate(c: &Value) -> String {
    let name = ["title", "label", "placeholder", "id"].iter().map(|k| py_text(c.get(*k))).find(|s| !s.is_empty()).unwrap_or_default();
    format!("{} '{}'", py_text(c.get("role")), name).trim().to_string()
}

fn score_candidate(target: &[String], roles: Option<&[&str]>, c: &Value) -> f64 {
    let cw: Vec<String> = words(&candidate_text(c));
    let mut s = if target.is_empty() {
        if roles.is_some() { 0.6 } else { 0.0 }
    } else {
        let hit = target
            .iter()
            .filter(|w| {
                cw.contains(w) || cw.iter().any(|x| x.chars().count() > 2 && (x.starts_with(w.as_str()) || w.starts_with(x.as_str())))
            })
            .count();
        hit as f64 / target.len() as f64
    };
    let role = py_text(c.get("role"));
    if let Some(r) = roles {
        s = if r.contains(&role.as_str()) { s + 0.3 } else { s * 0.5 };
    }
    if role == "AXStaticText" {
        s *= 0.8;
    } else if !interactive(&role) {
        s *= 0.6;
    }
    if num(c, "w", 1.0) <= 0.0 || num(c, "h", 1.0) <= 0.0 {
        s = 0.0;
    }
    s.min(1.0)
}

/// Best AX candidate for a description, with ordinals ("second result").
pub fn match_ax<'a>(target: &str, candidates: &'a [Value]) -> Option<(&'a Value, f64)> {
    let toks = words(target);
    let ord = toks.iter().find_map(|t| ordinal(t));
    let mut roles: Option<Vec<&str>> = None;
    for t in &toks {
        if let Some(r) = role_words(t) {
            let set = roles.get_or_insert_with(Vec::new);
            for x in r {
                if !set.contains(x) {
                    set.push(x);
                }
            }
        }
    }
    let content: Vec<String> =
        toks.iter().filter(|t| !STOP.contains(&t.as_str()) && ordinal(t).is_none() && role_words(t).is_none()).cloned().collect();
    let scored: Vec<(f64, &Value)> = candidates
        .iter()
        .map(|c| (score_candidate(&content, roles.as_deref(), c), c))
        .filter(|(s, _)| *s > 0.0)
        .collect();
    let best = scored.iter().map(|(s, _)| *s).fold(f64::NEG_INFINITY, f64::max);
    if scored.is_empty() || best < 0.5 {
        return None;
    }
    let Some(ord) = ord else {
        // max by (score, -y); the first of equals wins.
        let mut pick = scored[0];
        for &(s, c) in &scored[1..] {
            let (ps, pc) = pick;
            if s > ps || (s == ps && -num(c, "y", 0.0) > -num(pc, "y", 0.0)) {
                pick = (s, c);
            }
        }
        return Some((pick.1, pick.0));
    };
    // Ordinals: among good matches keep the most common role, then count in reading order.
    let group: Vec<(f64, &Value)> = scored.iter().copied().filter(|(s, _)| *s >= best - 0.15).collect();
    let mut counts: Vec<(String, usize)> = Vec::new();
    for (_, c) in &group {
        let r = py_text(c.get("role"));
        match counts.iter_mut().find(|(k, _)| *k == r) {
            Some((_, n)) => *n += 1,
            None => counts.push((r, 1)),
        }
    }
    let key = |(r, n): &(String, usize)| (*n, interactive(r) && r != "AXStaticText");
    let mut role = &counts[0];
    for c in &counts[1..] {
        if key(c) > key(role) {
            role = c;
        }
    }
    let role = role.0.clone();
    let mut rows: Vec<&Value> = group.iter().map(|(_, c)| *c).filter(|c| py_text(c.get("role")) == role).collect();
    rows.sort_by(|a, b| {
        let ka = (crate::util::py_round(num(a, "y", 0.0) / 8.0), num(a, "x", 0.0));
        let kb = (crate::util::py_round(num(b, "y", 0.0) / 8.0), num(b, "x", 0.0));
        ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
    });
    if rows.is_empty() {
        return None;
    }
    let i = if ord == -1 { rows.len() as i64 - 1 } else { ord - 1 };
    let c = rows.get(usize::try_from(i).ok()?)?;
    Some((c, best))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub x: i64,
    pub y: i64,
    pub label: String,
    pub via: String,
}

fn found(c: &Value, via: &str) -> Found {
    Found {
        x: (num(c, "x", 0.0) + num(c, "w", 0.0) / 2.0) as i64,
        y: (num(c, "y", 0.0) + num(c, "h", 0.0) / 2.0) as i64,
        label: describe_candidate(c),
        via: via.into(),
    }
}

/// A vision model that points at a described target on the newest frame
/// (resolve.py ProviderGrounder), and answers `check` questions.
pub struct Grounder {
    pub name: String,
    provider: Rc<Provider>,
}

impl Grounder {
    /// The configured grounder, or None ("" = AX only, or no key for it).
    pub fn from_spec(spec: &str) -> Option<Grounder> {
        let spec = spec.trim();
        if spec.is_empty() {
            return None;
        }
        let (vendor, model) = split_spec(spec);
        // Gemini computer use stands in as the plain Gemini API here.
        let usable = if vendor == "gemini-computer-use" { format!("gemini:{model}") } else { spec.to_string() };
        if let Some(v) = key_vendor(&usable) {
            api_key(&v)?;
        }
        let provider = Provider::new(&usable).ok()?;
        Some(Grounder { name: spec.to_string(), provider: Rc::new(provider) })
    }

    async fn ask(&self, system: &str, prompt: String, frame: &FrameRef) -> Option<String> {
        let msgs = vec![Msg { role: "system", content: system.into() }, Msg { role: "user", content: prompt }];
        let mut rx = self.provider.stream(msgs, vec![frame.clone()], 200);
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                PEvent::Text(t) => text.push_str(&t),
                PEvent::Error(_) => return None,
                PEvent::Headers => {}
            }
        }
        Some(text)
    }

    pub async fn locate(&self, target: &str, frame: &FrameRef) -> Option<(i64, i64)> {
        let grid = self.provider.coordinate_space() == "norm1000";
        let units = if grid {
            "on a 0-1000 grid (0 0 top-left, 1000 1000 bottom-right)".to_string()
        } else {
            format!("in screenshot pixels (the screenshot is {}x{})", frame.width, frame.height)
        };
        let prompt = format!(
            "Click the center of: {target}.\nReply with exactly one line `click X Y` {units}, or `say \"not found\"` if it is not visible."
        );
        let text = self.ask("You are a GUI grounding model. Output one command line only.", prompt, frame).await?;
        for line in text.lines() {
            let p = if grid {
                match parse_line(line, Some(1001), Some(1001), 0, None) {
                    Some(Parsed::Command(c)) => Some(grid_to_frame(c, frame.width, frame.height)),
                    other => other,
                }
            } else {
                parse_line(line, Some(frame.width), Some(frame.height), 0, None)
            };
            if let Some(Parsed::Command(c)) = p {
                if POINTER.contains(&c.verb.as_str()) && c.args.contains_key("x") {
                    return Some((c.int("x"), c.int("y")));
                }
            }
        }
        None
    }

    /// Yes/no about the frame; None when the model gave neither.
    pub async fn verify(&self, question: &str, frame: &FrameRef) -> Option<bool> {
        let prompt = format!("Look at this screenshot and answer with one word, yes or no.\nQuestion: {question}");
        let text = self.ask("You verify what a screenshot shows. Answer yes or no.", prompt, frame).await?;
        let first = words(&text).into_iter().next()?;
        match first.as_str() {
            "yes" | "ye" => Some(true),
            "no" => Some(false),
            _ => None,
        }
    }
}

// ------------------------------------------------------------- line helpers
static VERB_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[-*•>]+\s*|\d+[.)]\s+|`+)?([A-Za-z_]+)\b").unwrap());

#[derive(Debug, PartialEq)]
struct RefMatch {
    start: usize,
    end: usize,
    desc: Option<String>,
    tref: Option<String>,
}

/// `@"target"`, `@'target'` and `@tN` refs (agent.py REF), at the start or after whitespace, `(` or `,`.
fn find_refs(text: &str) -> Vec<RefMatch> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = text[i..].find('@') {
        let at = i + off;
        let prev = text[..at].chars().next_back();
        let ok_before = prev.is_none_or(|c| c.is_whitespace() || c == '(' || c == ',');
        let rest = &text[at + 1..];
        let mut hit = None;
        if ok_before {
            if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                if let Some(close) = rest[1..].find(q) {
                    if close > 0 {
                        hit = Some(RefMatch { start: at, end: at + 2 + close + 1, desc: Some(rest[1..1 + close].to_string()), tref: None });
                    }
                }
            } else if let Some(digits) = rest.strip_prefix('t') {
                let n = digits.chars().take_while(|c| c.is_ascii_digit()).count();
                let after = digits[n..].chars().next();
                if n > 0 && after.is_none_or(|c| !(c.is_alphanumeric() || c == '_')) {
                    hit = Some(RefMatch { start: at, end: at + 2 + n, desc: None, tref: Some(format!("t{}", &digits[..n])) });
                }
            }
        }
        match hit {
            Some(m) => {
                i = m.end;
                out.push(m);
            }
            None => i = at + 1,
        }
    }
    out
}

fn escaped(text: &[char], i: usize) -> bool {
    let mut n = 0;
    while i >= n + 1 && text[i - n - 1] == '\\' {
        n += 1;
    }
    n % 2 == 1
}

/// The text inside the last balanced parenthesis group at the end, quotes aside.
fn trailing_group(text: &str) -> Option<String> {
    if !text.ends_with(')') {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut depth, mut quoted) = (0i32, false);
    for i in (0..chars.len()).rev() {
        let c = chars[i];
        if c == '"' && !escaped(&chars, i) {
            quoted = !quoted;
        } else if quoted {
            continue;
        } else if c == ')' {
            depth += 1;
        } else if c == '(' {
            depth -= 1;
            if depth == 0 {
                return Some(chars[i + 1..chars.len() - 1].iter().collect());
            }
        }
    }
    None
}

const ACT_FAIL: &[&str] = &["denied", "error", "skipped", "busy", "refused"];

/// True when one `act` result says that line did not run.
pub fn act_failed(status: &str) -> bool {
    let text = status.trim();
    if text.is_empty() || text == "no result" {
        return true;
    }
    let outcome = trailing_group(text);
    let known = |o: &str| ACT_FAIL.iter().any(|p| o.starts_with(p)) || o.starts_with("ok") || o.starts_with("pointer ");
    let Some(outcome) = outcome.filter(|o| known(o)) else {
        return !text.ends_with("(ok)");
    };
    if outcome.starts_with("ok") {
        return false;
    }
    if outcome.starts_with("pointer ") {
        let kind = outcome.split_whitespace().nth(1).map(|k| k.trim_end_matches(',')).unwrap_or("");
        return !matches!(kind, "done" | "pressed");
    }
    ACT_FAIL.iter().any(|p| outcome.starts_with(p))
}

fn text_arg(args: &Value, k: &str, default: &str) -> Result<String, String> {
    match args.get(k) {
        None | Some(Value::Null) => Ok(default.into()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("bad arguments: {k} must be text")),
    }
}

fn lines_arg(args: &Value) -> Result<Vec<String>, String> {
    match args.get("lines") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(s.lines().filter(|l| !l.trim().is_empty()).map(String::from).collect()),
        Some(Value::Array(a)) => {
            a.iter().map(|v| v.as_str().map(String::from).ok_or_else(|| "bad arguments: lines must be text".to_string())).collect()
        }
        Some(_) => Err("bad arguments: lines must be a list of text".into()),
    }
}

fn last_chars(s: &str, n: usize) -> String {
    let len = s.chars().count();
    s.chars().skip(len.saturating_sub(n)).collect()
}

// ------------------------------------------------------------------- agent
struct ToolCtl {
    cancel: Notify,
    /// The server cancelled the call: it gets no reply.
    by_server: Cell<bool>,
    /// A background watcher (delegate), aborted instead of answered.
    watcher: bool,
    handle: RefCell<Option<AbortHandle>>,
}

pub struct Agent {
    pub s: Rc<Session>,
    pub backend: Rc<Backend>,
    grounder: Option<Grounder>,
    decider: Decider,
    has_ax: bool,
    speak: bool,
    last_voice_t: Cell<f64>,
    last_tool_t: Cell<f64>,
    refs: RefCell<Vec<Found>>,
    running: RefCell<Vec<Rc<ToolCtl>>>,
    by_call: RefCell<HashMap<String, Rc<ToolCtl>>>,
    answered: RefCell<VecDeque<(String, Value)>>,
    loops: RefCell<Vec<AbortHandle>>,
    audio_tx: mpsc::Sender<Vec<u8>>,
    act_lock: tokio::sync::Mutex<()>,
    last_act_t: Cell<Option<f64>>,
    agent_text: RefCell<String>,
    user_text: RefCell<String>,
    pub usage: RefCell<Usage>,
    pub audio_s: Cell<f64>,
    pub frames_sent: Cell<u64>,
    pub tool_calls: Cell<u64>,
    pub repeated_calls: Cell<u64>,
    started: Instant,
}

impl Agent {
    /// Build and connect a backend for `spec`; Err carries (provider name, reason).
    pub async fn start(s: Rc<Session>, spec: &str, speak: bool) -> Result<Rc<Agent>, (String, String)> {
        let (backend, events) = make_backend(spec, s.cfg.live_silence_ms).map_err(|e| (spec.to_string(), format!("ValueError: {e}")))?;
        let backend = Rc::new(backend);
        if let Err(e) = backend.connect(&live_prompt()).await {
            backend.close().await;
            return Err((backend.name(), format!("ProviderError: {e}")));
        }
        let (audio_tx, audio_rx) = mpsc::channel(500);
        let agent = Rc::new(Agent {
            has_ax: s.has_capability("ax.query"),
            grounder: Grounder::from_spec(&s.cfg.grounder),
            decider: Decider::from_spec(&s.cfg.decider),
            s,
            backend,
            speak,
            last_voice_t: Cell::new(-1e9),
            last_tool_t: Cell::new(-1e9),
            refs: RefCell::default(),
            running: RefCell::default(),
            by_call: RefCell::default(),
            answered: RefCell::default(),
            loops: RefCell::default(),
            audio_tx,
            act_lock: tokio::sync::Mutex::new(()),
            last_act_t: Cell::new(None),
            agent_text: RefCell::default(),
            user_text: RefCell::default(),
            usage: RefCell::default(),
            audio_s: Cell::new(0.0),
            frames_sent: Cell::new(0),
            tool_calls: Cell::new(0),
            repeated_calls: Cell::new(0),
            started: Instant::now(),
        });
        let a = agent.clone();
        let ev = tokio::task::spawn_local(async move { a.event_loop(events).await });
        let a = agent.clone();
        let fr = tokio::task::spawn_local(async move { a.frame_loop().await });
        let a = agent.clone();
        let au = tokio::task::spawn_local(async move { a.audio_loop(audio_rx).await });
        *agent.loops.borrow_mut() = vec![ev.abort_handle(), fr.abort_handle(), au.abort_handle()];
        Ok(agent)
    }

    pub async fn close(&self) {
        self.cancel_tools();
        let me = tokio::task::try_id();
        for h in self.loops.borrow_mut().drain(..) {
            if Some(h.id()) != me {
                h.abort();
            }
        }
        self.backend.close().await;
        let mins = (self.started.elapsed().as_secs_f64() / 60.0).max(1e-6);
        let u = *self.usage.borrow();
        eprintln!(
            "live: {} ended after {:.1} min, {} frames, {:.0} s of audio, {} tool calls, about ${:.4}",
            self.backend.name(),
            mins,
            self.frames_sent.get(),
            self.audio_s.get(),
            self.tool_calls.get(),
            u.cost(&self.backend.model())
        );
    }

    /// Ask the running tool calls to stop; returns their tasks so a caller can
    /// wait until they let go of the session. The calling task is left alone
    /// (`task stop` is itself a tool and has to finish).
    pub fn cancel_tools(&self) -> Vec<AbortHandle> {
        let me = tokio::task::try_id();
        let mut out = Vec::new();
        for ctl in self.running.borrow().iter() {
            let Some(h) = ctl.handle.borrow().clone() else { continue };
            if Some(h.id()) == me || h.is_finished() {
                continue;
            }
            if ctl.watcher {
                h.abort();
            } else {
                ctl.cancel.notify_one();
            }
            out.push(h);
        }
        out
    }

    fn busy_tools(&self) -> bool {
        self.running.borrow().iter().any(|c| c.handle.borrow().as_ref().is_some_and(|h| !h.is_finished()))
    }

    /// Client mic PCM16 24 kHz. Never blocks the receive loop.
    pub fn feed_audio(&self, pcm: &[u8]) {
        let _ = self.audio_tx.try_send(pcm.to_vec());
    }

    fn now(&self) -> f64 {
        self.s.clock.now()
    }

    // ----------------------------------------------------------------- pumps
    async fn audio_loop(self: Rc<Self>, mut rx: mpsc::Receiver<Vec<u8>>) {
        let mut warned = false;
        while let Some(pcm) = rx.recv().await {
            self.audio_s.set(self.audio_s.get() + pcm.len() as f64 / 2.0 / 24000.0);
            if voiced(&pcm) {
                self.last_voice_t.set(self.now());
            }
            if let Err(e) = self.backend.send_audio(&pcm, 24000).await {
                if !warned {
                    eprintln!("live: audio not sent: {e}");
                    warned = true;
                }
            }
        }
    }

    /// Seconds between frames right now: the backend's max while the user
    /// speaks or a tool runs, one frame per IDLE_GAP_S otherwise.
    pub fn frame_gap(&self) -> f64 {
        let now = self.now();
        let busy = now - self.last_voice_t.get() < 1.0 || now - self.last_tool_t.get() < BUSY_HOLD_S || self.busy_tools();
        let fast = 1.0 / self.backend.max_fps().max(0.05);
        if busy { fast } else { fast.max(IDLE_GAP_S) }
    }

    /// Change-gated frames at <= the backend's fps (paced by activity).
    async fn frame_loop(self: Rc<Self>) {
        let ring = &self.s.ring;
        let mut last_seq = 0u64;
        let mut last_sent: Option<Instant> = None;
        let mut prev: Option<Small> = None;
        loop {
            let after = last_seq;
            let f = ring.wait_for(|f| f.seq > after, 5.0).await;
            if f.is_none() {
                if let Some(f) = ring.newest() {
                    if prev.is_some() && self.backend.idle_s() > KEEPALIVE_S {
                        let _ = self.backend.send_frame(&f).await; // keeps the idle close away
                    }
                }
                continue;
            }
            // Wait out the gap, but wake early when the user starts talking.
            loop {
                let since = last_sent.map(|t| t.elapsed().as_secs_f64()).unwrap_or(1e9);
                let wait = self.frame_gap() - since;
                if wait <= 0.0 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs_f64(wait.min(0.1))).await;
            }
            let Some(f) = ring.newest() else { continue };
            last_seq = f.seq;
            let Some(small) = Small::of(&f.jpeg) else { continue };
            if prev.as_ref().is_some_and(|p| !p.differs(&small)) {
                continue;
            }
            if let Ok(true) = self.backend.send_frame(&f).await {
                self.frames_sent.set(self.frames_sent.get() + 1);
                last_sent = Some(Instant::now());
                prev = Some(small);
            }
        }
    }

    async fn event_loop(self: Rc<Self>, mut events: Events) {
        while let Some(ev) = events.recv().await {
            let closed = ev == LiveEvent::Closed;
            self.on_event(ev).await;
            if closed {
                let mine = self.s.live.borrow().as_ref().is_some_and(|a| Rc::ptr_eq(a, &self));
                if mine {
                    self.s.live_stop(true, true).await;
                }
                return;
            }
        }
    }

    async fn on_event(self: &Rc<Self>, ev: LiveEvent) {
        let s = &self.s;
        match ev {
            LiveEvent::ToolCall { id, name, args } => {
                let known = !id.is_empty() && (self.by_call.borrow().contains_key(&id) || self.answer_of(&id).is_some());
                if known {
                    // The same call again (a reconnect that resends it): never a second click.
                    self.repeated_calls.set(self.repeated_calls.get() + 1);
                    if let Some(r) = self.answer_of(&id) {
                        self.reply(&id, &name, r).await;
                    }
                    return;
                }
                let ctl = Rc::new(ToolCtl { cancel: Notify::new(), by_server: Cell::new(false), watcher: false, handle: RefCell::new(None) });
                let me = self.clone();
                let c2 = ctl.clone();
                let id2 = id.clone();
                let h = tokio::task::spawn_local(async move { me.tool(c2, id2, name, args).await });
                *ctl.handle.borrow_mut() = Some(h.abort_handle());
                self.track(ctl.clone());
                if !id.is_empty() {
                    self.by_call.borrow_mut().insert(id, ctl);
                }
            }
            LiveEvent::ToolCancel(ids) => {
                for id in ids {
                    if let Some(ctl) = self.by_call.borrow().get(&id) {
                        if ctl.handle.borrow().as_ref().is_some_and(|h| !h.is_finished()) {
                            ctl.by_server.set(true);
                            ctl.cancel.notify_one();
                        }
                    }
                }
            }
            LiveEvent::TranscriptIn { text, finished } => {
                let t = if finished { text } else { format!("{}{}", self.user_text.borrow(), text) };
                *self.user_text.borrow_mut() = t.clone();
                s.emit("live.transcript", json!({"role": "user", "text": last_chars(&t, 400), "final": finished}));
            }
            LiveEvent::TranscriptOut(text) => {
                self.agent_text.borrow_mut().push_str(&text);
                let t = last_chars(&self.agent_text.borrow(), 400);
                s.emit("live.transcript", json!({"role": "agent", "text": t, "final": false}));
            }
            LiveEvent::AudioOut(pcm) => {
                if self.speak {
                    s.emit_media(3, &pcm);
                }
            }
            LiveEvent::Activity(active) => {
                if active {
                    self.user_text.borrow_mut().clear();
                }
                s.emit("live.activity", json!({"who": "user", "active": active}));
            }
            LiveEvent::Interrupted => {
                self.agent_text.borrow_mut().clear();
                s.emit("live.activity", json!({"who": "agent", "active": false, "interrupted": true}));
            }
            LiveEvent::TurnComplete => {
                let t = std::mem::take(&mut *self.agent_text.borrow_mut());
                if !t.trim().is_empty() {
                    s.emit("live.transcript", json!({"role": "agent", "text": last_chars(&t, 400), "final": true}));
                }
            }
            LiveEvent::Usage(u) => self.usage.borrow_mut().add(&u),
            LiveEvent::Error(e) => eprintln!("live: {}", take(&e, 200)),
            LiveEvent::Closed => {}
        }
    }

    fn track(&self, ctl: Rc<ToolCtl>) {
        let mut r = self.running.borrow_mut();
        r.retain(|c| c.handle.borrow().as_ref().is_some_and(|h| !h.is_finished()));
        r.push(ctl);
    }

    fn answer_of(&self, id: &str) -> Option<Value> {
        self.answered.borrow().iter().find(|(k, _)| k == id).map(|(_, v)| v.clone())
    }

    fn remember(&self, id: &str, result: &Value) {
        if id.is_empty() {
            return;
        }
        let mut a = self.answered.borrow_mut();
        a.retain(|(k, _)| k != id);
        a.push_back((id.to_string(), result.clone()));
        while a.len() > 64 {
            a.pop_front();
        }
    }

    async fn reply(&self, id: &str, name: &str, result: Value) {
        self.remember(id, &result);
        if let Err(e) = self.backend.send_tool_result(id, name, &result).await {
            eprintln!("live: tool reply: {}", take(&e, 200));
        }
    }

    async fn tool(self: Rc<Self>, ctl: Rc<ToolCtl>, id: String, name: String, args: Value) {
        self.last_tool_t.set(self.now());
        let result = tokio::select! {
            biased;
            _ = ctl.cancel.notified() => None,
            r = self.run_tool(&name, &args) => Some(r),
        };
        match result {
            Some(r) => {
                self.last_tool_t.set(self.now());
                self.tool_calls.set(self.tool_calls.get() + 1);
                self.reply(&id, &name, r).await;
            }
            None if ctl.by_server.get() => {
                // Cancelled by the model before it answered: still never run again.
                if self.answer_of(&id).is_none() {
                    self.remember(&id, &json!({"ok": false, "error": "cancelled"}));
                }
            }
            None => self.reply(&id, &name, json!({"ok": false, "error": "stopped by the user"})).await,
        }
        let mut calls = self.by_call.borrow_mut();
        if calls.get(&id).is_some_and(|c| Rc::ptr_eq(c, &ctl)) {
            calls.remove(&id);
        }
    }

    async fn run_tool(self: &Rc<Self>, name: &str, args: &Value) -> Value {
        let out: Result<Value, String> = async {
            Ok(match name {
                "act" => self.tool_act(lines_arg(args)?).await,
                "find" => self.tool_find(&text_arg(args, "target", "")?).await,
                "check" => self.tool_check(&text_arg(args, "question", "")?).await,
                "say" => self.tool_say(&text_arg(args, "text", "")?),
                "draw" => self.tool_draw(lines_arg(args)?).await,
                "task" => self.tool_task(&text_arg(args, "op", "status")?, &text_arg(args, "text", "")?).await,
                other => json!({"ok": false, "error": format!("unknown tool {other}")}),
            })
        }
        .await;
        out.unwrap_or_else(|e| json!({"ok": false, "error": take(&e, 200)}))
    }

    fn add_ref(&self, f: Found) -> String {
        let mut r = self.refs.borrow_mut();
        r.push(f);
        format!("t{}", r.len())
    }

    fn get_ref(&self, key: &str) -> Option<Found> {
        let n: usize = key.strip_prefix('t')?.parse().ok()?;
        self.refs.borrow().get(n.checked_sub(1)?).cloned()
    }

    // -------------------------------------------------------------- resolver
    async fn ax_query(&self) -> Option<Vec<Value>> {
        let key = format!("ax_{}", crate::util::hex_id(16));
        let mut data = Map::new();
        data.insert("query_id".into(), json!(key));
        let reply = self.s.request(&key, "ax.query", 2.0, data).await?;
        if reply.as_object().is_none_or(|o| o.is_empty()) {
            return None;
        }
        Some(reply.get("elements").and_then(Value::as_array).map(|a| a.iter().filter(|e| e.is_object()).cloned().collect()).unwrap_or_default())
    }

    /// A choice question over the numbered AX table (only the scripted decider answers it here).
    async fn choose(&self, target: &str, cands: &[Value]) -> Option<Value> {
        let Decider::Fake { answers, .. } = &self.decider else { return None };
        let mut usable: Vec<&Value> = cands.iter().filter(|c| num(c, "w", 0.0) > 0.0 && num(c, "h", 0.0) > 0.0).take(40).collect();
        if usable.is_empty() {
            return None;
        }
        usable.sort_by(|a, b| {
            let ka = (crate::util::py_round(num(a, "y", 0.0) / 8.0), num(a, "x", 0.0));
            let kb = (crate::util::py_round(num(b, "y", 0.0) / 8.0), num(b, "x", 0.0));
            ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
        });
        let _ = target;
        let options: Vec<String> = usable
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let v = py_text(c.get("value"));
                let tail = if v.is_empty() { String::new() } else { format!(" = {}", repr(take(&v, 40))) };
                format!("{}. {}{tail}", i + 1, describe_candidate(c))
            })
            .collect();
        let choice = answers.get("target").and_then(Value::as_str).map(String::from).unwrap_or_else(|| options[0].clone());
        let i = options.iter().position(|o| *o == choice)?;
        Some(usable[i].clone())
    }

    /// AX first (retrying briefly: the element may be about to appear), then the grounder.
    pub async fn find(&self, target: &str, wait_s: f64) -> Option<Found> {
        let deadline = Instant::now() + Duration::from_secs_f64(wait_s);
        let mut cands: Option<Vec<Value>> = None;
        if self.has_ax {
            loop {
                cands = self.ax_query().await;
                let Some(c) = &cands else { break };
                if let Some((hit, _)) = match_ax(target, c) {
                    return Some(found(hit, "ax"));
                }
                let left = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
                if left <= 0.0 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs_f64(AX_POLL_S.min(left))).await;
            }
        }
        if let Some(c) = cands.as_ref().filter(|c| !c.is_empty()) {
            if let Some(hit) = self.choose(target, c).await {
                return Some(found(&hit, "ax+choice"));
            }
        }
        let frame = self.s.ring.newest();
        if let (Some(g), Some(frame)) = (&self.grounder, frame) {
            if let Ok(Some((x, y))) = tokio::time::timeout(Duration::from_secs(15), g.locate(target, &frame)).await {
                return Some(Found { x, y, label: target.into(), via: format!("grounder:{}", g.name) });
            }
        }
        None
    }

    // ----------------------------------------------------------------- tools
    async fn tool_find(&self, target: &str) -> Value {
        let Some(f) = self.find(target, 0.6).await else {
            return json!({"ok": true, "found": false, "target": target});
        };
        self.s.emit(
            "ink.draw",
            json!({"shape": "circle", "params": {"x": f.x - 14, "y": f.y - 14, "w": 28, "h": 28}, "color": "#4285ff", "ttl_ms": 900}),
        );
        let (label, via) = (f.label.clone(), f.via.clone());
        let r = self.add_ref(f);
        json!({"ok": true, "found": true, "ref": r, "label": label, "via": via})
    }

    /// Replace @"target" / @tN with coordinates.
    async fn resolve_line(&self, line: &str) -> Result<String, String> {
        let m = VERB_RE.captures(line);
        let verb = m
            .as_ref()
            .map(|m| {
                let w = m[1].to_lowercase();
                verb_alias(&w).map(String::from).unwrap_or(w)
            })
            .unwrap_or_default();
        let mut resolved = line.to_string();
        let refs = find_refs(line);
        if (POINTER.contains(&verb.as_str()) || verb == "point") && !refs.is_empty() {
            let end = m.as_ref().map(|m| m.get(0).unwrap().end()).unwrap_or(0);
            let target_at = line.len() - line[end..].trim_start().len();
            let mut parts = String::new();
            let mut pos = 0;
            for r in refs {
                if verb == "point" && r.start != target_at {
                    continue;
                }
                parts.push_str(&line[pos..r.start]);
                let f = match (&r.desc, &r.tref) {
                    (Some(desc), _) => {
                        let f = self.find(desc, 1.5).await.ok_or_else(|| format!("could not find {} on screen", repr(desc)))?;
                        self.add_ref(f.clone());
                        f
                    }
                    (None, Some(t)) => self.get_ref(t).ok_or_else(|| format!("unknown ref {t}"))?,
                    _ => unreachable!(),
                };
                parts.push_str(&format!("{} {}", f.x, f.y));
                pos = r.end;
            }
            parts.push_str(&line[pos..]);
            resolved = parts;
        }
        let frame = self.s.ring.newest();
        let p = parse_line(&resolved, frame.as_ref().map(|f| f.width), frame.as_ref().map(|f| f.height), 0, None);
        let cmd = match p {
            Some(Parsed::Rejected(r)) => return Err(format!("bad line {}: {}", repr(line), r.reason)),
            None => return Err(format!("not a command: {}", repr(line))),
            Some(Parsed::Command(c)) => c,
        };
        if POINTER.contains(&cmd.verb.as_str()) {
            let pts: Vec<(&str, &str)> = if cmd.verb == "drag" { vec![("x1", "y1"), ("x2", "y2")] } else { vec![("x", "y")] };
            for (kx, ky) in pts {
                if !cmd.args.contains_key(kx) {
                    continue;
                }
                let (x, y) = (cmd.int(kx) as f64, cmd.int(ky) as f64);
                let near = self
                    .refs
                    .borrow()
                    .iter()
                    .any(|f| (f.x as f64 - x).abs() <= RAW_TOLERANCE_PX && (f.y as f64 - y).abs() <= RAW_TOLERANCE_PX);
                if !near {
                    return Err(format!("{}: use @\"description\" or a find ref, not raw coordinates", repr(line)));
                }
            }
        }
        Ok(resolved)
    }

    async fn tool_act(self: &Rc<Self>, lines: Vec<String>) -> Value {
        if lines.is_empty() {
            return json!({"ok": false, "error": "no lines"});
        }
        let mut done: Vec<String> = Vec::new();
        let _lock = self.act_lock.lock().await;
        // One turn for the whole batch: nothing else can act between two lines.
        let Some(_turn) = self.s.live_turn() else {
            return json!({"ok": false, "done": done, "error": "busy: another action is running (task stop to cancel it)"});
        };
        for line in lines.iter().take(12) {
            let resolved = match self.resolve_line(line.trim()).await {
                Ok(r) => r,
                Err(e) => return json!({"ok": false, "done": done, "error": e}),
            };
            let out = match self.s.live_act(&[resolved], self.backend.scripted()).await {
                Ok(o) => o,
                Err(e) => return json!({"ok": false, "done": done, "error": e}),
            };
            let status = out.last().cloned().unwrap_or_else(|| "no result".into());
            done.push(status.clone());
            self.last_act_t.set(Some(self.now()));
            if act_failed(&status) {
                return json!({"ok": false, "done": done, "error": status});
            }
        }
        json!({"ok": true, "done": done})
    }

    /// Draw lines only, through the same path as act. @"target" becomes its centre.
    async fn tool_draw(self: &Rc<Self>, lines: Vec<String>) -> Value {
        if lines.is_empty() {
            return json!({"ok": false, "error": "no lines"});
        }
        let frame = self.s.ring.newest();
        let mut ready = Vec::new();
        for line in lines.iter().take(12) {
            let mut line = line.trim().to_string();
            while let Some(r) = find_refs(&line).into_iter().next() {
                let f = match (&r.desc, &r.tref) {
                    (Some(d), _) => self.find(d, 1.5).await,
                    (None, Some(t)) => self.get_ref(t),
                    _ => None,
                };
                let Some(f) = f else {
                    let what = r.desc.clone().or(r.tref.clone()).unwrap_or_default();
                    return json!({"ok": false, "error": format!("could not find {} on screen", repr(&what))});
                };
                if r.desc.is_some() {
                    self.add_ref(f.clone());
                }
                line = format!("{}{} {}{}", &line[..r.start], f.x, f.y, &line[r.end..]);
            }
            match parse_line(&line, frame.as_ref().map(|f| f.width), frame.as_ref().map(|f| f.height), 0, None) {
                Some(Parsed::Command(c)) if crate::draw::is_any_draw_verb(&c.verb) => ready.push(c.raw.clone()),
                Some(Parsed::Rejected(r)) => return json!({"ok": false, "error": format!("{}: {}", repr(&line), r.reason)}),
                _ => return json!({"ok": false, "error": format!("{}: not a draw line", repr(&line))}),
            }
        }
        let out = {
            let _lock = self.act_lock.lock().await;
            match self.s.live_act(&ready, self.backend.scripted()).await {
                Ok(o) => o,
                Err(e) => return json!({"ok": false, "error": e}),
            }
        };
        let ok = !out.iter().any(|o| o.contains("denied") || o.contains("error") || o.contains("not drawn"));
        json!({"ok": ok, "done": out})
    }

    async fn tool_check(&self, question: &str) -> Value {
        if let Some(t) = self.last_act_t.get() {
            // look at a frame taken after the last action
            self.s.ring.wait_for(|f| f.t > t + 0.15, 1.2).await;
        }
        let Some(frame) = self.s.ring.newest() else {
            return json!({"ok": false, "error": "no screen frame"});
        };
        let q = if question.is_empty() { "Is the task done?" } else { question };
        if let Decider::Fake { .. } = self.decider {
            return match self.decider.predicate("check", q).await {
                Some(p) => json!({"ok": true, "answer": if p >= 0.5 { "yes" } else { "no" }, "probability": (p * 100.0).round() / 100.0}),
                None => json!({"ok": false, "error": "no answer"}),
            };
        }
        let Some(g) = &self.grounder else {
            return json!({"ok": false, "error": "no verifier is set up here: look at the screen yourself"});
        };
        match tokio::time::timeout(Duration::from_secs(8), g.verify(q, &frame)).await {
            Ok(Some(yes)) => json!({"ok": true, "answer": if yes { "yes" } else { "no" }}),
            Ok(None) => json!({"ok": false, "error": "no answer"}),
            Err(_) => json!({"ok": false, "error": "TimeoutError: the verifier took too long"}),
        }
    }

    fn tool_say(&self, text: &str) -> Value {
        self.s.emit("say", json!({"text": take(text, 300)}));
        json!({"ok": true})
    }

    async fn tool_task(self: &Rc<Self>, op: &str, text: &str) -> Value {
        let s = &self.s;
        match op {
            "delegate" => {
                if text.trim().is_empty() {
                    return json!({"ok": false, "error": "delegate needs text"});
                }
                // The live model wrote this text: never a user task for memory.
                let t = match s.start(text, None, None, None, None, false).await {
                    Ok(t) => t,
                    Err(Fault::DryRunOnly) => return json!({"ok": false, "error": Fault::DryRunOnly.message()}),
                    Err(e) => return json!({"ok": false, "error": e.message()}),
                };
                let id = t.get("task_id").and_then(Value::as_i64).unwrap_or(0);
                let ctl = Rc::new(ToolCtl { cancel: Notify::new(), by_server: Cell::new(false), watcher: true, handle: RefCell::new(None) });
                let me = self.clone();
                let h = tokio::task::spawn_local(async move { me.watch_delegate(id).await });
                *ctl.handle.borrow_mut() = Some(h.abort_handle());
                self.track(ctl);
                json!({
                    "ok": true,
                    "task_id": id,
                    "state": t.get("state").cloned().unwrap_or(Value::Null),
                    "note": "the planner is working; you will get a note when it ends",
                })
            }
            "add" => {
                let t = s.tasks.borrow_mut().add(text, false);
                s.publish_tasks(None);
                json!({"ok": true, "task_id": t.id})
            }
            "stop" => {
                s.stop(true).await;
                json!({"ok": true})
            }
            _ => {
                let list = s.tasks.borrow().list();
                let recent: Vec<Value> = list[list.len().saturating_sub(8)..].iter().map(|t| s.describe(t)).collect();
                json!({"ok": true, "tasks": recent})
            }
        }
    }

    async fn watch_delegate(self: Rc<Self>, task_id: i64) {
        while self.s.job_running() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let Some(t) = self.s.tasks.borrow().get(task_id) else { return };
        let d = self.s.describe(&t);
        let note = d.get("notes").and_then(Value::as_array).and_then(|n| n.last()).and_then(Value::as_str).unwrap_or("").to_string();
        let state = d.get("state").and_then(Value::as_str).unwrap_or("").to_string();
        let msg = format!("[Freefall note] Delegated task #{task_id} ended ({state}): {note}");
        let _ = self.backend.send_text(take(&msg, 500)).await;
    }
}

/// A frame shrunk to 160 px wide, grey, for change detection (agent.py diff_box).
struct Small {
    size: (u32, u32),
    px: Vec<u8>,
}

impl Small {
    fn of(jpeg: &[u8]) -> Option<Small> {
        let img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).ok()?;
        let (w, h) = (img.width(), img.height());
        if w == 0 || h == 0 {
            return None;
        }
        let sw = 160u32;
        let sh = ((h as f64 * sw as f64 / w as f64).round() as u32).max(1);
        let px = image::imageops::resize(&img.to_luma8(), sw, sh, image::imageops::FilterType::Triangle).into_raw();
        Some(Small { size: (w, h), px })
    }
    fn differs(&self, other: &Small) -> bool {
        self.size != other.size || self.px.len() != other.px.len() || self.px.iter().zip(&other.px).any(|(a, b)| a.abs_diff(*b) > 24)
    }
}

/// Put the usual reasons Gemini Live refuses a key in plain words, keeping
/// Google's own reason after them.
pub fn plain_live_error(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let plain = if has(&["api key not valid", "api_key_invalid", "invalid api key"]) {
        "Google refused your Gemini key. Check it in AI Studio, then add it again with `freefall setup`."
    } else if has(&["resource_exhausted", "quota", "rate limit", "code=1011, reason=quota", "429"]) {
        "Your Gemini key hit Live's limit (a free key allows 65,000 tokens a minute). Wait a minute and try again."
    } else if has(&["billing", "failed_precondition", "permission_denied", "not available in your", "not supported", "not found for api version", "not_found"]) {
        "Google won't run Gemini Live for this key. Live is free on a free AI Studio key, so check that the key is from AI Studio and that Live works in your country."
    } else if has(&["unavailable", "high demand", "overloaded"]) {
        "Gemini Live is busy right now. Try again in a minute."
    } else {
        return raw.to_string();
    };
    format!("{plain} ({})", take(raw, 160))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<Value> {
        vec![
            json!({"role": "AXStaticText", "value": "Fixture", "x": 907, "y": 526, "w": 54, "h": 20}),
            json!({"role": "AXTextField", "placeholder": "Search", "id": "search-field", "x": 907, "y": 558, "w": 259, "h": 20}),
            json!({"role": "AXButton", "label": "Search", "id": "search-button", "x": 1172, "y": 558, "w": 57, "h": 20}),
            json!({"role": "AXStaticText", "id": "result-label", "value": "Results for Jev", "x": 907, "y": 590, "w": 120, "h": 15}),
            json!({"role": "AXButton", "title": "Jev result 1", "id": "result-1", "x": 907, "y": 612, "w": 90, "h": 16}),
            json!({"role": "AXButton", "title": "Jev result 2", "id": "result-2", "x": 907, "y": 632, "w": 90, "h": 16}),
            json!({"role": "AXButton", "title": "Jev result 3", "id": "result-3", "x": 907, "y": 652, "w": 90, "h": 16}),
        ]
    }

    #[test]
    fn live_errors_in_plain_words() {
        let e = plain_live_error("Gemini Live WebSocket closed (code=1011, reason=You exceeded your current quota)");
        assert!(e.starts_with("Your Gemini key hit Live's limit"), "{e}");
        let e = plain_live_error("Gemini Live WebSocket closed (code=1007, reason=API key not valid. Please pass a valid API key.)");
        assert!(e.starts_with("Google refused your Gemini key"), "{e}");
        let e = plain_live_error("Gemini Live setup error: FAILED_PRECONDITION User location is not supported for the API use.");
        assert!(e.starts_with("Google won't run Gemini Live"), "{e}");
        assert_eq!(plain_live_error("Gemini Live WebSocket closed (code=1000)"), "Gemini Live WebSocket closed (code=1000)");
    }

    #[test]
    fn match_ax_targets_and_ordinals() {
        let f = fixture();
        let id = |t: &str| match_ax(t, &f).map(|(c, _)| c["id"].as_str().unwrap_or("").to_string());
        assert_eq!(id("search field").as_deref(), Some("search-field"));
        assert_eq!(id("Search button").as_deref(), Some("search-button"));
        assert_eq!(id("second result").as_deref(), Some("result-2"));
        assert_eq!(id("last result").as_deref(), Some("result-3"));
        assert_eq!(id("purple elephant"), None);
        let hit = found(match_ax("search field", &f).unwrap().0, "ax");
        assert_eq!((hit.x, hit.y), (1036, 568));
        let hit = found(match_ax("second result", &f).unwrap().0, "ax");
        assert_eq!((hit.x, hit.y), (952, 640));
    }

    #[test]
    fn voiced_and_resample() {
        let tone: Vec<u8> = (0..2400).flat_map(|i| (((i % 48) as i16 - 24) * 500).to_le_bytes()).collect();
        assert!(voiced(&tone));
        assert!(!voiced(&vec![0u8; 4800]));
        assert_eq!(resample_pcm16(&vec![0u8; 4800], 24000, 16000).len(), 3200);
    }

    #[test]
    fn usage_cost() {
        let meta = json!({
            "promptTokensDetails": [{"modality": "AUDIO", "tokenCount": 1_000_000}, {"modality": "VIDEO", "tokenCount": 1_000_000}],
            "responseTokensDetails": [{"modality": "AUDIO", "tokenCount": 1_000_000}],
        });
        let u = usage_from(meta.as_object().unwrap());
        assert_eq!((u.in_audio, u.in_image, u.out_audio), (1_000_000, 1_000_000, 1_000_000));
        assert!((u.cost("gemini-4-live") - 16.0).abs() < 1e-9);
    }

    #[test]
    fn gemini_events_parse_like_upstream() {
        let msg = json!({
            "toolCall": {"functionCalls": [{"id": "c1", "name": "act", "args": {"lines": ["press enter"]}}]},
            "serverContent": {
                "inputTranscription": {"text": "open notes", "finished": true},
                "modelTurn": {"parts": [{"text": "thinking", "thought": true}, {"text": "On it"}]},
                "outputTranscription": {"text": " now"},
                "turnComplete": true,
            },
            "usageMetadata": {"promptTokenCount": 10, "responseTokenCount": 2},
        });
        let ev = gemini_events(&msg);
        assert_eq!(
            ev,
            vec![
                LiveEvent::ToolCall { id: "c1".into(), name: "act".into(), args: json!({"lines": ["press enter"]}) },
                LiveEvent::TranscriptIn { text: "open notes".into(), finished: true },
                LiveEvent::TranscriptOut("On it".into()),
                LiveEvent::TranscriptOut(" now".into()),
                LiveEvent::TurnComplete,
                LiveEvent::Usage(Usage { in_text: 10, out_text: 2, ..Usage::default() }),
            ]
        );
        let cut = json!({"serverContent": {"interrupted": true, "outputTranscription": {"text": "tail"}, "turnComplete": true, "interactionStatus": "IN_PROGRESS"}});
        assert_eq!(gemini_events(&cut), vec![LiveEvent::Interrupted]);
        let cancel = json!({"toolCallCancellation": {"ids": ["c1", 7]}});
        assert_eq!(gemini_events(&cancel), vec![LiveEvent::ToolCancel(vec!["c1".into(), "7".into()])]);
    }

    #[test]
    fn setup_message_and_url() {
        assert_eq!(
            gemini_ws_url(""),
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );
        assert_eq!(
            gemini_ws_url("http://127.0.0.1:9/v1alpha"),
            "ws://127.0.0.1:9/ws/google.ai.generativelanguage.v1alpha.GenerativeService.BidiGenerateContent"
        );
        let s = gemini_setup("gemini-4-live", "sys", Some(300), Some("h1"));
        let s = &s["setup"];
        assert_eq!(s["model"], "models/gemini-4-live");
        assert_eq!(s["realtimeInputConfig"]["automaticActivityDetection"]["silenceDurationMs"], 300);
        assert_eq!(s["sessionResumption"]["handle"], "h1");
        assert_eq!(s["tools"][0]["functionDeclarations"].as_array().unwrap().len(), 6);
        assert!(s["tools"][0]["functionDeclarations"][0].get("behavior").is_none());
    }

    #[test]
    fn refs_and_act_outcomes() {
        let r = find_refs("click @\"search field\" then @t12, x@t3 (@'b')");
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].desc.as_deref(), Some("search field"));
        assert_eq!(r[1].tref.as_deref(), Some("t12"));
        assert_eq!(r[2].desc.as_deref(), Some("b"));
        assert!(!act_failed("click 1 2 (ok)"));
        assert!(!act_failed("type \"denied\" (ok)"));
        assert!(act_failed("click 1 2 (denied: risk 1.00 (not confirmed))"));
        assert!(act_failed("click @\"Send (ok)\" (refused)"));
        assert!(act_failed("busy: another action is running"));
        assert!(act_failed(""));
        assert!(!act_failed("click 1 2 (pointer done)"));
        assert!(act_failed("click 1 2 (pointer moved, 3 px)"));
    }

    /// A local stand-in for the Gemini Live socket: setup, a tool call and its
    /// reply, then goAway and a resumed session with the handle.
    #[tokio::test(flavor = "current_thread")]
    async fn gemini_live_round_trip_and_resume() {
        use tokio_tungstenite::accept_async;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let text = |m: Ws| -> Value { serde_json::from_str(m.to_text().unwrap()).unwrap() };
            // first socket
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let setup = text(ws.next().await.unwrap().unwrap());
            assert_eq!(setup["setup"]["model"], "models/gemini-4-live");
            assert!(setup["setup"]["sessionResumption"].get("handle").is_none());
            ws.send(Ws::text(r#"{"setupComplete":{}}"#)).await.unwrap();
            ws.send(Ws::text(r#"{"sessionResumptionUpdate":{"newHandle":"h-1","resumable":true}}"#)).await.unwrap();
            ws.send(Ws::text(r#"{"toolCall":{"functionCalls":[{"id":"c1","name":"say","args":{"text":"hi"}}]}}"#)).await.unwrap();
            let reply = text(ws.next().await.unwrap().unwrap());
            assert_eq!(reply["toolResponse"]["functionResponses"][0]["id"], "c1");
            assert_eq!(reply["toolResponse"]["functionResponses"][0]["response"]["ok"], true);
            ws.send(Ws::text(r#"{"goAway":{"timeLeft":"1s"}}"#)).await.unwrap();
            // the client rotates: second socket resumes with the handle
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let setup = text(ws.next().await.unwrap().unwrap());
            assert_eq!(setup["setup"]["sessionResumption"]["handle"], "h-1");
            ws.send(Ws::text(r#"{"setupComplete":{}}"#)).await.unwrap();
            ws.send(Ws::text(r#"{"serverContent":{"outputTranscription":{"text":"done"},"turnComplete":true}}"#)).await.unwrap();
            let audio = text(ws.next().await.unwrap().unwrap());
            assert_eq!(audio["realtimeInput"]["audio"]["mimeType"], "audio/pcm;rate=16000");
            let _ = ws.close(None).await;
        });
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let (tx, mut rx) = mpsc::unbounded_channel();
                let g = Rc::new(GeminiLive::new("gemini-4-live", "k".into(), &format!("http://127.0.0.1:{port}/v1beta"), Some(300), tx));
                g.connect("sys").await.unwrap();
                let ev = rx.recv().await.unwrap();
                assert_eq!(ev, LiveEvent::ToolCall { id: "c1".into(), name: "say".into(), args: json!({"text": "hi"}) });
                g.send_json(json!({"toolResponse": {"functionResponses": [{"id": "c1", "name": "say", "response": {"ok": true}}]}}))
                    .await
                    .unwrap();
                assert_eq!(rx.recv().await.unwrap(), LiveEvent::TranscriptOut("done".into()));
                assert_eq!(rx.recv().await.unwrap(), LiveEvent::TurnComplete);
                assert_eq!(g.reconnects.get(), 1);
                g.send_audio(&[0u8; 320]).await.unwrap();
                g.close().await;
            })
            .await;
        server.await.unwrap();
    }


    /// Reaches Google's Live endpoint over TLS with a made-up key and expects
    /// Google to refuse the key (not a TLS or network failure). Run with
    /// `cargo test --release -- --ignored live_reaches_google` on a machine
    /// with internet access.
    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn live_reaches_google() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (tx, _rx) = mpsc::unbounded_channel();
                let g = Rc::new(GeminiLive::new("gemini-4-live", "not-a-real-key".into(), "", Some(300), tx));
                let err = g.connect("test").await.expect_err("a made-up key must be refused");
                eprintln!("google said: {err}");
                for bad in ["cannot reach", "certificate", "timed out", "tls", "TLS", "proxy"] {
                    assert!(!err.contains(bad), "network or TLS failure, not a key refusal: {err}");
                }
            })
            .await;
    }

}
