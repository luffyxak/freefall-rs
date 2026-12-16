//! Configuration (config.py). Lookup order, later wins: defaults,
//! ~/.config/freefall/config.toml (or --config PATH), FREEFALL_* environment,
//! CLI flags.

pub const DEFAULT_MAX_TURNS: usize = 6;
pub const DRIVE_MAX_TURNS: usize = 10;

#[derive(Debug, Clone)]
pub struct Config {
    pub provider: String,
    pub decider: String,
    pub stt: String,
    pub stt_language: String,
    pub max_turns: usize,
    pub max_seconds: f64,
    pub max_tokens: u32,
    pub frames_per_turn: usize,
    pub app_response_timeout_s: f64,
    pub coordinate_space: String,
    pub risk_threshold: f64,
    pub risk_timeout_s: f64,
    pub risk_check: String,
    pub risk_fast_path: bool,
    pub confirmations: bool,
    pub pointer: String,
    pub ring_size: usize,
    pub data_dir: String,
    pub runs_dir: String,
    pub host: String,
    pub port: u16,
    /// Live mode: the realtime model (Gemini Live), the grounding model that
    /// points at described targets, the pause that ends a spoken turn, and
    /// the opt-in that lets Live stream the mic while push-to-talk stays local.
    pub live_provider: String,
    pub grounder: String,
    pub live_silence_ms: u32,
    pub live: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            provider: "openrouter:google/gemini-3.1-flash-lite".into(),
            decider: "openai:gpt-6-luna".into(),
            stt: "openai:gpt-4o-mini-transcribe".into(),
            stt_language: String::new(),
            max_turns: 0,
            max_seconds: 120.0,
            max_tokens: 600,
            frames_per_turn: 1,
            app_response_timeout_s: 1.5,
            coordinate_space: "auto".into(),
            risk_threshold: 0.6,
            risk_timeout_s: 2.5,
            risk_check: "mutating".into(),
            risk_fast_path: true,
            confirmations: true,
            pointer: String::new(),
            ring_size: 8,
            data_dir: "~/.freefall".into(),
            runs_dir: "runs".into(),
            host: "127.0.0.1".into(),
            port: 8765,
            live_provider: crate::live::DEFAULT_LIVE.into(),
            grounder: "gemini:gemini-3.5-flash-lite".into(),
            live_silence_ms: 300,
            live: false,
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(format!("FREEFALL_{name}")).ok().filter(|s| !s.is_empty())
}

fn parse<T: std::str::FromStr>(name: &str, raw: &str) -> Result<T, String> {
    raw.trim().parse().map_err(|_| format!("FREEFALL_{name}: cannot read {raw:?}"))
}

fn boolean(name: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("FREEFALL_{name}: expected a boolean, not {raw:?}")),
    }
}

impl Config {
    /// Defaults, then FREEFALL_* environment variables.
    pub fn load() -> Result<Config, String> {
        Self::load_from(None).map(|(c, _)| c)
    }

    /// Defaults, the config file (`path`, else the user's file if it exists),
    /// then FREEFALL_* environment variables. Also returns the file read, if any.
    pub fn load_from(path: Option<&str>) -> Result<(Config, Option<std::path::PathBuf>), String> {
        let mut c = Config::default();
        let file = match path {
            Some(p) => Some(std::path::PathBuf::from(crate::util::expand_home(p))),
            None => Some(config_path()).filter(|p| p.is_file()),
        };
        if let Some(f) = &file {
            let raw = std::fs::read_to_string(f).map_err(|e| format!("cannot read {}: {e}", f.display()))?;
            let table: toml::Table =
                raw.trim_start_matches('\u{feff}').parse().map_err(|e| format!("{}: {e}", f.display()))?;
            c.apply(&table).map_err(|e| format!("{}: {e}", f.display()))?;
        }
        c.load_env()?;
        Ok((c, file))
    }

    /// Settings from a parsed config file. Unknown names are an error, so a typo is not silently ignored.
    pub fn apply(&mut self, t: &toml::Table) -> Result<(), String> {
        fn text(k: &str, v: &toml::Value) -> Result<String, String> {
            v.as_str().map(String::from).ok_or(format!("{k} must be text in quotes"))
        }
        fn num(k: &str, v: &toml::Value) -> Result<f64, String> {
            v.as_float().or(v.as_integer().map(|i| i as f64)).ok_or(format!("{k} must be a number"))
        }
        fn whole(k: &str, v: &toml::Value) -> Result<i64, String> {
            v.as_integer().ok_or(format!("{k} must be a whole number"))
        }
        fn flag(k: &str, v: &toml::Value) -> Result<bool, String> {
            v.as_bool().ok_or(format!("{k} must be true or false"))
        }
        let size = |k: &str, v: &toml::Value| -> Result<usize, String> {
            usize::try_from(whole(k, v)?).map_err(|_| format!("{k} cannot be negative"))
        };
        for (k, v) in t {
            match k.replace('-', "_").as_str() {
                "provider" => self.provider = text(k, v)?,
                "decider" => self.decider = text(k, v)?,
                "stt" => self.stt = text(k, v)?,
                "stt_language" => self.stt_language = text(k, v)?,
                "max_turns" => self.max_turns = size(k, v)?,
                "max_seconds" => self.max_seconds = num(k, v)?,
                "max_tokens" => self.max_tokens = u32::try_from(whole(k, v)?).map_err(|_| format!("{k} is out of range"))?,
                "frames_per_turn" => self.frames_per_turn = size(k, v)?,
                "app_response_timeout_s" => self.app_response_timeout_s = num(k, v)?,
                "coordinate_space" => self.coordinate_space = text(k, v)?,
                "risk_threshold" => self.risk_threshold = num(k, v)?,
                "risk_timeout_s" => self.risk_timeout_s = num(k, v)?,
                "risk_check" => self.risk_check = text(k, v)?,
                "risk_fast_path" => self.risk_fast_path = flag(k, v)?,
                "confirmations" => self.confirmations = flag(k, v)?,
                "pointer" => self.pointer = text(k, v)?,
                "ring_size" => self.ring_size = size(k, v)?,
                "data_dir" => self.data_dir = text(k, v)?,
                "runs_dir" => self.runs_dir = text(k, v)?,
                "host" => self.host = text(k, v)?,
                "port" => self.port = u16::try_from(whole(k, v)?).map_err(|_| format!("{k} must be 1 to 65535"))?,
                "live_provider" => self.live_provider = text(k, v)?,
                "grounder" => self.grounder = text(k, v)?,
                "live_silence_ms" => {
                    self.live_silence_ms = u32::try_from(whole(k, v)?).map_err(|_| format!("{k} is out of range"))?
                }
                "live" => self.live = flag(k, v)?,
                other => return Err(format!("unknown setting {other:?}")),
            }
        }
        Ok(())
    }

    fn load_env(&mut self) -> Result<(), String> {
        let c = self;
        macro_rules! s {
            ($f:ident, $n:literal) => {
                if let Some(v) = env($n) {
                    c.$f = v;
                }
            };
        }
        macro_rules! p {
            ($f:ident, $n:literal) => {
                if let Some(v) = env($n) {
                    c.$f = parse($n, &v)?;
                }
            };
        }
        s!(provider, "PROVIDER");
        s!(decider, "DECIDER");
        s!(stt, "STT");
        s!(stt_language, "STT_LANGUAGE");
        p!(max_turns, "MAX_TURNS");
        p!(max_seconds, "MAX_SECONDS");
        p!(max_tokens, "MAX_TOKENS");
        p!(frames_per_turn, "FRAMES_PER_TURN");
        p!(app_response_timeout_s, "APP_RESPONSE_TIMEOUT_S");
        s!(coordinate_space, "COORDINATE_SPACE");
        p!(risk_threshold, "RISK_THRESHOLD");
        p!(risk_timeout_s, "RISK_TIMEOUT_S");
        s!(risk_check, "RISK_CHECK");
        s!(pointer, "POINTER");
        p!(ring_size, "RING_SIZE");
        s!(data_dir, "DATA_DIR");
        s!(runs_dir, "RUNS_DIR");
        if let Some(v) = env("RISK_FAST_PATH") {
            c.risk_fast_path = boolean("RISK_FAST_PATH", &v)?;
        }
        s!(live_provider, "LIVE_PROVIDER");
        s!(grounder, "GROUNDER");
        p!(live_silence_ms, "LIVE_SILENCE_MS");
        if let Some(v) = env("LIVE") {
            c.live = boolean("LIVE", &v)?;
        }
        if let Some(v) = env("CONFIRMATIONS") {
            c.confirmations = boolean("CONFIRMATIONS", &v)?;
        }
        c.validate()
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(0.0..=1.0).contains(&self.risk_threshold) {
            return Err("risk_threshold must be between 0 and 1 (check FREEFALL_RISK_THRESHOLD or the config file)".into());
        }
        if self.data_dir.trim().is_empty() {
            return Err("data_dir cannot be blank (check FREEFALL_DATA_DIR or the config file)".into());
        }
        if self.ring_size < 1 {
            return Err(format!("ring_size must be between 1 and {} (check FREEFALL_RING_SIZE or the config file)", i64::MAX));
        }
        if self.frames_per_turn < 1 {
            return Err("frames_per_turn must be at least 1 (check FREEFALL_FRAMES_PER_TURN or the config file)".into());
        }
        if !self.max_seconds.is_finite() || self.max_seconds <= 0.0 {
            return Err("max_seconds must be a positive number (check FREEFALL_MAX_SECONDS or the config file)".into());
        }
        Ok(())
    }

    /// The user's own max_turns wins; otherwise Drive gets more turns.
    pub fn turns_for(&self, mode: &str) -> usize {
        if self.max_turns > 0 {
            self.max_turns
        } else if mode == "drive" {
            DRIVE_MAX_TURNS
        } else {
            DEFAULT_MAX_TURNS
        }
    }
}

/// ~/.config/freefall/config.toml, the file `freefall setup` writes (same place as Python Freefall).
pub fn config_path() -> std::path::PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.config", std::env::var("HOME").unwrap_or_else(|_| ".".into())));
    std::path::PathBuf::from(base).join("freefall/config.toml")
}
