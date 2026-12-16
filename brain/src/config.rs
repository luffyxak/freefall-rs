//! Configuration (config.py): defaults, FREEFALL_* environment, CLI overrides.
//! The TOML config file is not read by this port (see README).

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
        let mut c = Config::default();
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
        if let Some(v) = env("CONFIRMATIONS") {
            c.confirmations = boolean("CONFIRMATIONS", &v)?;
        }
        c.validate()?;
        Ok(c)
    }

    pub fn validate(&self) -> Result<(), String> {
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
