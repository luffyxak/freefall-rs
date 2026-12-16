//! Speech to text for push to talk (audio/stt.py, audio/utterance.py,
//! audio/local_speech.py).
//!
//! Specs:
//!   whisper:base | whisper:small | whisper:turbo | whisper:tiny
//!                           Whisper on this computer (whisper.cpp, Metal on Apple
//!                           silicon). The model is downloaded once, pinned to one
//!                           revision and checked against its SHA-256. After that
//!                           nothing leaves the machine to transcribe.
//!   whisper-local[:model]   a Whisper server on this computer (loopback only)
//!   openai:<model>, groq:<model>, openai-compatible:<model>
//!                           an OpenAI-style /audio/transcriptions endpoint
//!   fake:<text>             fixed text (tests)
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::provider::{base_url, split_spec};

pub const RATE: u32 = 16_000;
pub const DEFAULT_LOCAL: &str = "whisper:base";
const LOCAL_SERVER: &str = "whisper-local";
const LOCAL_SERVER_URL: &str = "http://127.0.0.1:8178/v1";

/// One whisper.cpp model file on Hugging Face, pinned to a commit.
pub struct LocalModel {
    pub spec: &'static str,
    pub file: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub about: &'static str,
}

const REPO: &str = "ggerganov/whisper.cpp";
const REVISION: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";

pub const MODELS: &[LocalModel] = &[
    LocalModel {
        spec: "whisper:base",
        file: "ggml-base.bin",
        bytes: 147_951_465,
        sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        about: "148 MB, fast, good for short English commands",
    },
    LocalModel {
        spec: "whisper:small",
        file: "ggml-small.bin",
        bytes: 487_601_967,
        sha256: "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
        about: "488 MB, more accurate, better with accents and other languages",
    },
    LocalModel {
        spec: "whisper:turbo",
        file: "ggml-large-v3-turbo-q5_0.bin",
        bytes: 574_041_195,
        sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        about: "574 MB, most accurate, slower on older Macs",
    },
    LocalModel {
        spec: "whisper:tiny",
        file: "ggml-tiny.bin",
        bytes: 77_691_713,
        sha256: "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
        about: "78 MB, fastest, least accurate",
    },
];

pub fn local_model(spec: &str) -> Option<&'static LocalModel> {
    let spec = spec.trim().to_ascii_lowercase();
    MODELS.iter().find(|m| m.spec == spec)
}

/// True when the audio never leaves this computer ("Voice stays on this Mac").
pub fn stays_local(spec: &str) -> bool {
    split_spec(spec).0 == LOCAL_SERVER || local_model(spec).is_some()
}

pub fn models_root() -> PathBuf {
    if let Ok(d) = std::env::var("FREEFALL_MODELS_DIR")
        && !d.is_empty()
    {
        return crate::util::expand_home(&d).into();
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    if cfg!(target_os = "macos") {
        PathBuf::from(home).join("Library/Application Support/Freefall/models/whisper-cpp")
    } else {
        PathBuf::from(home).join(".freefall/models/whisper-cpp")
    }
}

pub fn model_path(m: &LocalModel) -> PathBuf {
    models_root().join(m.file)
}

/// Sizes only: the hash was checked when the file was written.
pub fn installed(m: &LocalModel) -> bool {
    std::fs::metadata(model_path(m)).is_ok_and(|md| md.is_file() && md.len() == m.bytes)
}

// ------------------------------------------------------------- download

/// Download progress of the model being fetched, 0.0..=1.0.
static DOWNLOADING: Mutex<Option<(&'static str, f64)>> = Mutex::new(None);

pub fn download_progress(spec: &str) -> Option<f64> {
    let g = DOWNLOADING.lock().ok()?;
    g.and_then(|(s, p)| (s == spec).then_some(p))
}

struct DownloadGuard;
impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = DOWNLOADING.lock() {
            *g = None;
        }
    }
}

/// Fetch the model once. The file appears under its name only after its
/// hash matched, so a stopped download never looks installed.
pub async fn install(m: &'static LocalModel, mut progress: impl FnMut(f64)) -> Result<PathBuf, String> {
    let target = model_path(m);
    if installed(m) {
        return Ok(target);
    }
    {
        let mut g = DOWNLOADING.lock().map_err(|_| "download state poisoned")?;
        if g.is_some() {
            return Err("Another speech model download is running. Try again when it ends.".into());
        }
        *g = Some((m.spec, 0.0));
    }
    let _guard = DownloadGuard;
    let dir = models_root();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create the speech model folder {}: {e}", dir.display()))?;
    let url = format!("https://huggingface.co/{REPO}/resolve/{REVISION}/{}", m.file);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Download failed ({}). Check your connection and try again.", e.without_url()))?;
    if !resp.status().is_success() {
        return Err(format!("Download failed (HTTP {}). Try again later.", resp.status().as_u16()));
    }
    let part = dir.join(format!("{}.part", m.file));
    let mut f = std::fs::File::create(&part).map_err(|e| format!("Cannot save the speech model: {e}"))?;
    let mut digest = Sha256::new();
    let mut got: u64 = 0;
    let mut resp = resp;
    let result: Result<(), String> = async {
        while let Some(chunk) =
            resp.chunk().await.map_err(|e| format!("Download failed ({}). Try again.", e.without_url()))?
        {
            got += chunk.len() as u64;
            if got > m.bytes {
                return Err(format!("The downloaded file {} is larger than expected. Try again.", m.file));
            }
            f.write_all(&chunk).map_err(|e| format!("Cannot save the speech model: {e}"))?;
            digest.update(&chunk);
            let p = got as f64 / m.bytes as f64;
            if let Ok(mut g) = DOWNLOADING.lock() {
                *g = Some((m.spec, p));
            }
            progress(p);
        }
        f.flush().map_err(|e| format!("Cannot save the speech model: {e}"))?;
        let hex: String = digest.clone().finalize().iter().map(|b| format!("{b:02x}")).collect();
        if got != m.bytes || hex != m.sha256 {
            return Err(format!("The downloaded file {} is not the expected one. Try again.", m.file));
        }
        Ok(())
    }
    .await;
    drop(f);
    match result {
        Ok(()) => {
            std::fs::rename(&part, &target).map_err(|e| format!("Cannot save the speech model: {e}"))?;
            Ok(target)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// A progress line for a terminal: "Downloading whisper:base ... 42% (62 of 148 MB)".
pub fn progress_printer(m: &'static LocalModel) -> impl FnMut(f64) {
    let mut last = Instant::now() - Duration::from_secs(10);
    let mut last_pct = -1i64;
    let total = m.bytes as f64 / 1e6;
    move |p| {
        let pct = (p * 100.0).floor() as i64;
        if pct != last_pct && (last.elapsed() >= Duration::from_millis(250) || pct == 100) {
            last = Instant::now();
            last_pct = pct;
            print!("\rDownloading speech model {} ... {pct:>3}% ({:.0} of {total:.0} MB)", m.spec, p * total);
            let _ = std::io::stdout().flush();
            if pct == 100 {
                println!();
            }
        }
    }
}

// ----------------------------------------------------------- transcribe

#[derive(Debug)]
pub enum SttError {
    /// The vendor needs a key that is not set (label, env name).
    MissingKey(String, String),
    /// Shown to the user as is.
    User(String),
    /// Anything else: logged, the user sees a short reason.
    Other(String),
}

pub async fn transcribe(spec: &str, language: &str, pcm: &[u8], rate: u32) -> Result<String, SttError> {
    let language = normalize_language(language).map_err(SttError::User)?;
    let (vendor, model) = split_spec(spec);
    if vendor == "fake" {
        return Ok(fake(&model, pcm, rate));
    }
    if let Some(m) = local_model(spec) {
        return transcribe_local(m, &language, pcm, rate).await;
    }
    match vendor.as_str() {
        LOCAL_SERVER => {
            let url = std::env::var("FREEFALL_WHISPER_LOCAL_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| LOCAL_SERVER_URL.into());
            let base = loopback_url(&url).map_err(SttError::User)?;
            let model = if model.is_empty() { "whisper-1".to_string() } else { model };
            let wav = pcm_to_wav(&resample(pcm, rate, RATE), RATE);
            http_transcribe(&base, &model, None, &language, wav, true).await
        }
        "openai" | "groq" | "openai-compatible" => {
            let key = crate::provider::api_key(&vendor);
            if key.is_none() && vendor != "openai-compatible" {
                let env = if vendor == "groq" { "GROQ_API_KEY" } else { "OPENAI_API_KEY" };
                let label = if vendor == "groq" { "Groq" } else { "OpenAI" };
                return Err(SttError::MissingKey(label.into(), env.into()));
            }
            let base = if vendor == "groq" {
                std::env::var("FREEFALL_GROQ_BASE_URL").unwrap_or_else(|_| "https://api.groq.com/openai/v1".into())
            } else {
                base_url(&vendor)
            };
            http_transcribe(&base, &model, key.as_deref(), &language, pcm_to_wav(pcm, rate), false).await
        }
        _ => Err(SttError::User(format!(
            "Speech to text {spec} is not in the Rust brain. Run freefall setup and pick Whisper on this Mac."
        ))),
    }
}

/// Partial transcripts grow with audio length, like a real recognizer (FakeSTT).
fn fake(text: &str, pcm: &[u8], rate: u32) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let secs = pcm.len() as f64 / 2.0 / rate as f64;
    let n = ((secs * 3.0) as usize).clamp(1, words.len());
    words[..n].join(" ")
}

async fn http_transcribe(
    base: &str,
    model: &str,
    key: Option<&str>,
    language: &str,
    wav: Vec<u8>,
    local_only: bool,
) -> Result<String, SttError> {
    let mut builder = reqwest::Client::builder().connect_timeout(Duration::from_secs(if local_only { 2 } else { 10 }));
    if local_only {
        // A proxy or a redirect would carry the audio off this computer.
        builder = builder.no_proxy().redirect(reqwest::redirect::Policy::none());
    }
    let client = builder.timeout(Duration::from_secs(60)).build().map_err(|e| SttError::Other(e.to_string()))?;
    let part = reqwest::multipart::Part::bytes(wav)
        .file_name("audio.wav")
        .mime_str("audio/wav")
        .map_err(|e| SttError::Other(e.to_string()))?;
    let mut form = reqwest::multipart::Form::new()
        .text("model", model.to_string())
        .text("response_format", "json")
        .part("file", part);
    if !language.is_empty() {
        form = form.text("language", language.to_string());
    }
    let mut req = client.post(format!("{}/audio/transcriptions", base.trim_end_matches('/'))).multipart(form);
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    let resp = req.send().await.map_err(|e| {
        if local_only && e.is_connect() {
            SttError::User(format!(
                "No local speech-to-text server answers at {base}. Start it, or run freefall setup and pick Whisper on this Mac."
            ))
        } else if e.is_timeout() {
            SttError::User("Speech service timed out. Try again.".into())
        } else if e.is_connect() {
            SttError::User("Cannot reach the speech service.".into())
        } else {
            SttError::User("Speech service connection failed.".into())
        }
    })?;
    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(SttError::User(format!("Local speech-to-text answered with a redirect (HTTP {status}); refused.")));
    }
    if status >= 400 {
        return Err(SttError::User(format!("Transcription failed (HTTP {status}).")));
    }
    let v: serde_json::Value = resp.json().await.map_err(|e| SttError::Other(e.to_string()))?;
    Ok(v.get("text").and_then(|t| t.as_str()).unwrap_or("").trim().to_string())
}

/// The base URL if it points at this computer's loopback interface.
pub fn loopback_url(raw: &str) -> Result<String, String> {
    let u = url::Url::parse(raw).map_err(|_| format!("bad local speech-to-text URL {raw:?}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(format!("local speech-to-text URL must be http://127.0.0.1:PORT/v1, got {raw:?}"));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("local speech-to-text URL must not carry a user name or password".into());
    }
    let ok = match u.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !ok {
        return Err(format!(
            "local speech-to-text must listen on 127.0.0.1 (this computer only), got host {:?}",
            u.host_str().unwrap_or("")
        ));
    }
    Ok(u.as_str().trim_end_matches('/').to_string())
}

#[cfg(feature = "whisper")]
mod engine {
    use std::sync::Mutex;

    use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

    /// One model loaded, one utterance at a time.
    static MODEL: Mutex<Option<(&'static str, WhisperContext)>> = Mutex::new(None);

    pub fn run(m: &'static super::LocalModel, language: &str, samples: Option<&[f32]>) -> Result<String, String> {
        let mut g = MODEL.lock().map_err(|_| "speech model lock poisoned".to_string())?;
        if g.as_ref().is_none_or(|(s, _)| *s != m.spec) {
            *g = None;
            whisper_rs::install_logging_hooks();
            let path = super::model_path(m);
            let path = path.to_str().ok_or("model path is not UTF-8")?;
            let ctx = WhisperContext::new_with_params(path, WhisperContextParameters::default())
                .map_err(|e| format!("Cannot load the speech model {}: {e}", m.spec))?;
            *g = Some((m.spec, ctx));
        }
        let Some(samples) = samples else { return Ok(String::new()) };
        let (_, ctx) = g.as_ref().expect("loaded above");
        let mut state = ctx.create_state().map_err(|e| e.to_string())?;
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
        params.set_n_threads(threads as i32);
        params.set_language(Some(if language.is_empty() { "auto" } else { language }));
        params.set_no_context(true);
        params.set_no_timestamps(true);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        state.full(params, samples).map_err(|e| e.to_string())?;
        let mut text = String::new();
        for seg in state.as_iter() {
            if let Ok(s) = seg.to_str_lossy() {
                text.push_str(&s);
            }
        }
        Ok(text.trim().to_string())
    }
}

#[cfg(not(feature = "whisper"))]
mod engine {
    pub fn run(_: &'static super::LocalModel, _: &str, _: Option<&[f32]>) -> Result<String, String> {
        Err("This freefall was built without Whisper. Download the Mac release, or build with the default features.".into())
    }
}

fn not_ready(m: &LocalModel) -> Option<String> {
    if installed(m) {
        return None;
    }
    Some(match download_progress(m.spec) {
        Some(p) => format!("Downloading the speech model ({:.0}%). Try again in a moment.", p * 100.0),
        None => format!("The speech model {} is not downloaded. Run: freefall setup", m.spec),
    })
}

async fn transcribe_local(m: &'static LocalModel, language: &str, pcm: &[u8], rate: u32) -> Result<String, SttError> {
    if let Some(why) = not_ready(m) {
        return Err(SttError::User(why));
    }
    let mut samples = to_f32(&resample(pcm, rate, RATE));
    if samples.len() < RATE as usize / 10 {
        return Ok(String::new());
    }
    // whisper.cpp wants at least a second; pad short taps with silence.
    let min = RATE as usize * 11 / 10;
    if samples.len() < min {
        samples.resize(min, 0.0);
    }
    let lang = language.to_string();
    tokio::task::spawn_blocking(move || engine::run(m, &lang, Some(&samples)))
        .await
        .map_err(|e| SttError::Other(e.to_string()))?
        .map_err(SttError::User)
}

/// Load the model in the background so the first push to talk does not wait.
pub fn preload(spec: &str) {
    if let Some(m) = local_model(spec)
        && installed(m)
    {
        std::thread::spawn(move || {
            let _ = engine::run(m, "", None);
        });
    }
}

/// Transcribe a WAV file (16-bit PCM, any rate, mono or stereo) with `spec`.
pub async fn transcribe_wav(spec: &str, language: &str, wav: &[u8]) -> Result<String, String> {
    let (pcm, rate) = read_wav(wav)?;
    transcribe(spec, language, &pcm, rate).await.map_err(|e| match e {
        SttError::MissingKey(l, env) => format!("no key for {l} speech to text: set {env}"),
        SttError::User(s) | SttError::Other(s) => s,
    })
}

// --------------------------------------------------------------- audio

pub fn pcm_to_wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    let n = (pcm.len() / 2 * 2) as u32;
    let mut w = Vec::with_capacity(44 + n as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + n).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&n.to_le_bytes());
    w.extend_from_slice(&pcm[..n as usize]);
    w
}

/// 16-bit PCM WAV to mono PCM16 bytes and its rate.
pub fn read_wav(b: &[u8]) -> Result<(Vec<u8>, u32), String> {
    if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let mut i = 12;
    let (mut channels, mut rate, mut bits) = (0u16, 0u32, 0u16);
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let size = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
        let body = &b[i + 8..(i + 8 + size).min(b.len())];
        if id == b"fmt " && body.len() >= 16 {
            let format = u16::from_le_bytes([body[0], body[1]]);
            channels = u16::from_le_bytes([body[2], body[3]]);
            rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            bits = u16::from_le_bytes([body[14], body[15]]);
            if format != 1 && format != 0xFFFE {
                return Err("WAV must be PCM".into());
            }
        } else if id == b"data" {
            if bits != 16 || channels == 0 || rate == 0 {
                return Err("WAV must be 16-bit PCM".into());
            }
            let frame = 2 * channels as usize;
            let mut out = Vec::with_capacity(body.len() / channels as usize);
            for f in body.chunks_exact(frame) {
                let mut acc = 0i32;
                for c in 0..channels as usize {
                    acc += i16::from_le_bytes([f[2 * c], f[2 * c + 1]]) as i32;
                }
                out.extend_from_slice(&((acc / channels as i32) as i16).to_le_bytes());
            }
            return Ok((out, rate));
        }
        i += 8 + size + (size & 1);
    }
    Err("WAV has no data".into())
}

fn samples(pcm: &[u8]) -> impl Iterator<Item = i16> + '_ {
    pcm.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]))
}

fn to_f32(pcm: &[u8]) -> Vec<f32> {
    samples(pcm).map(|s| s as f32 / 32768.0).collect()
}

/// Linear interpolation, like numpy.interp in local_speech.py.
pub fn resample(pcm: &[u8], from: u32, to: u32) -> Vec<u8> {
    if from == to || from == 0 {
        return pcm[..pcm.len() / 2 * 2].to_vec();
    }
    let s: Vec<i16> = samples(pcm).collect();
    if s.is_empty() {
        return Vec::new();
    }
    let n = (s.len() as u64 * to as u64 / from as u64) as usize;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let at = i as f64 * from as f64 / to as f64;
        let j = at.floor() as usize;
        let frac = at - j as f64;
        let a = s[j.min(s.len() - 1)] as f64;
        let b = s[(j + 1).min(s.len() - 1)] as f64;
        let v = (a + (b - a) * frac).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

pub fn rms_dbfs(pcm: &[u8]) -> f64 {
    let (mut acc, mut n) = (0f64, 0usize);
    for s in samples(pcm) {
        acc += (s as f64) * (s as f64);
        n += 1;
    }
    if n == 0 || acc <= 0.0 {
        return -120.0;
    }
    20.0 * ((acc / n as f64).sqrt() / 32768.0).log10()
}

const SILENCE_DBFS: f64 = -55.0;

/// False for silence: nothing is transcribed for a recording without one loud enough moment.
pub fn heard_speech(pcm: &[u8], rate: u32) -> bool {
    let step = ((rate as f64 * 0.03) as usize * 2).max(2);
    pcm.chunks(step).any(|w| rms_dbfs(w) > SILENCE_DBFS)
}

/// The spoken words only; "" when the transcript holds nothing but noise tags
/// ("[BLANK_AUDIO]", "(coughing)", "*laughs*", "♪").
pub fn clean_transcript(text: &str) -> String {
    use std::sync::LazyLock;
    static TAGS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\[[^\]]*\]|\([^)]*\)|\*[^*]*\*|[♪♫]+").unwrap());
    let words = TAGS.replace_all(text, " ");
    if !words.chars().any(|c| c.is_alphanumeric()) {
        return String::new();
    }
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn norm(text: &str) -> String {
    let s: String = text.replace('’', "'").to_lowercase().nfd().collect();
    let s: String = s
        .chars()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .map(|c| if is_punct(c) && c != '\'' && c != '-' { ' ' } else { c })
        .collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    s.trim_matches(|c| c == ' ' || c == '\'' || c == '-').to_string()
}

fn is_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(c, '¡' | '¿' | '«' | '»' | '…' | '“' | '”' | '‘' | '،' | '؛' | '؟' | '。' | '、' | '！' | '？' | '，' | '।' | '・' | '–' | '—')
}

const STOP_WORDS: &[&str] = &[
    "stop", "stop it", "stop now", "stop that", "stop stop", "cancel", "cancel that", "cancel it", "abort", "halt",
    "never mind", "nevermind", "freeze", "arrête", "arrete", "arrêtez", "arretez", "arrête-toi", "arrête toi",
    "arrête ça", "stoppe", "annule", "annuler", "para", "pare", "detente", "alto", "cancela", "basta", "parar", "stopp",
    "abbrechen", "aufhören", "hör auf", "توقف", "وقف", "قف", "أوقف", "اوقف", "كفى", "إلغاء", "الغاء", "ألغ", "الغ",
    "रुको", "बंद करो", "रुक जाओ", "停", "停止", "停下", "别动", "取消", "止めて", "やめて", "ストップ", "止まれ", "멈춰", "그만",
    "정지", "стоп", "остановись", "хватит", "отмена",
];

/// True when the whole utterance is a stop word ("stop", "arrête", "توقف" ...).
pub fn is_stop(text: &str) -> bool {
    use std::sync::LazyLock;
    static WORDS: LazyLock<std::collections::HashSet<String>> =
        LazyLock::new(|| STOP_WORDS.iter().map(|w| norm(w)).collect());
    static POLITE: LazyLock<Vec<String>> = LazyLock::new(|| {
        ["hey", "ok", "okay", "please", "freefall", "s'il te plait", "por favor", "bitte", "من فضلك"]
            .iter()
            .map(|w| norm(w))
            .collect()
    });
    let mut s = norm(&clean_transcript(text));
    loop {
        let before = s.clone();
        for p in POLITE.iter() {
            if let Some(rest) = s.strip_prefix(&format!("{p} ")) {
                s = rest.to_string();
            }
            if let Some(rest) = s.strip_suffix(&format!(" {p}")) {
                s = rest.to_string();
            }
        }
        if s == before {
            break;
        }
    }
    let s = s.trim().to_string();
    if WORDS.contains(&s) {
        return true;
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    (parts.len() == 2 || parts.len() == 3) && parts.iter().all(|p| *p == parts[0]) && WORDS.contains(parts[0])
}

/// "es", "ES", "pt-BR" -> "es", "es", "pt". "" or "auto" -> "".
pub fn normalize_language(code: &str) -> Result<String, String> {
    let raw = code.trim().to_lowercase().replace('_', "-");
    if raw.is_empty() || raw == "auto" || raw == "detect" {
        return Ok(String::new());
    }
    let base = raw.split('-').next().unwrap_or("");
    if !(2..=3).contains(&base.len()) || !base.chars().all(|c| c.is_ascii_lowercase()) {
        return Err(format!("unknown language {code:?}: use an ISO 639-1 code such as es, fr or pt-BR, or auto"));
    }
    Ok(base.to_string())
}

pub fn path_display(p: &Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let s = p.display().to_string();
    if !home.is_empty() && s.starts_with(&home) { format!("~{}", &s[home.len()..]) } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_cleaning_and_stop_words() {
        assert_eq!(clean_transcript(" [BLANK_AUDIO] "), "");
        assert_eq!(clean_transcript("(coughing) open   Safari"), "open Safari");
        assert!(is_stop("Stop."));
        assert!(is_stop("okay stop please"));
        assert!(is_stop("stop, stop"));
        assert!(is_stop("Arrête !"));
        assert!(is_stop("توقف"));
        assert!(!is_stop("stop the timer"));
    }

    #[test]
    fn silence_and_resample() {
        let quiet = vec![0u8; 24000 * 2];
        assert!(!heard_speech(&quiet, 24000));
        let loud: Vec<u8> = (0..24000).flat_map(|i| (((i % 50) as i16 - 25) * 400).to_le_bytes()).collect();
        assert!(heard_speech(&loud, 24000));
        assert_eq!(resample(&loud, 24000, 16000).len(), 16000 * 2);
        let wav = pcm_to_wav(&loud, 24000);
        let (back, rate) = read_wav(&wav).unwrap();
        assert_eq!((back.len(), rate), (loud.len(), 24000));
    }

    #[test]
    fn loopback_only() {
        assert!(loopback_url("http://127.0.0.1:8178/v1").is_ok());
        assert!(loopback_url("http://localhost:8178/v1").is_err());
        assert!(loopback_url("http://10.0.0.2:8178/v1").is_err());
        assert_eq!(normalize_language("pt-BR").unwrap(), "pt");
        assert_eq!(normalize_language("auto").unwrap(), "");
    }
}
