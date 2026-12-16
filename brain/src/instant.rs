//! Instant commands (instant.py): a small grammar matched before any model call.
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::commands::{MAX_OPEN_CHARS as MAX_LINK_CHARS, MAX_TYPE_CHARS, quote};
use crate::keys::parse_combo;
use crate::links::{instant_link, link_error};
use crate::util::{char_len, printable, py_round};

pub const REPEAT_WINDOW_S: f64 = 15.0;
pub const NOTCH_PX: i64 = 120;
pub const DEFAULT_NOTCHES: i64 = 3;
pub const MAX_NOTCHES: i64 = 30;
pub const MAX_OPEN_CHARS: usize = 60;
pub const PAGE_FRACTION: f64 = 0.85;
pub const MAX_PAGES: i64 = 10;

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

static TASKY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(and|then|in|into|on|onto|to|with|for|from|at|about|after|before|until|so|that|which|if)\b|[,;:!?]")
});
static ARTICLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(a|an|the|my|some|this|that|new)\b"));
static OPEN_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^[\w .'&+~/-]+$"));
static POLITE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(?:please\s+|hey\s+freefall[,\s]+|freefall[,\s]+|can you\s+|could you\s+)+"));
static PLEASE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\splease[.!]*$"));
static OPEN_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)^open\s+(.+)$"));
static SCROLL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^scroll\s+(up|down)(?:\s+(?:by\s+)?(\d{1,3})(?:\s+(?:times|notches|steps|lines))?|\s+(a\s+(?:little\s+)?bit|a\s+little|a\s+lot|more))?$")
});
static PAGE_SCROLL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^(?:scroll|go|move)\s+(up|down)\s+(?:by\s+)?(?:(half)\s+(?:a\s+|of\s+a\s+)?|(a|one|two|three|four|five|\d{1,2})\s+(?:full\s+|whole\s+|entire\s+)?)(?:page|screen)s?$")
});
static PAGE_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^page\s+(up|down)$"));
static ANOTHER_PAGE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(?:another|one\s+more|next)\s+(?:full\s+)?(?:page|screen)$|^another(?:\s+one)?$"));
static TAB: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(?:(?:go|switch)\s+to\s+)?(?:the\s+)?(next|previous|prev)\s+tab$"));
static ZOOM: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^zoom\s+(in|out)$"));
static CLICK: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(?:(double|right)[\s-]+)?click(?:\s+(?:here|there|it|that))?$"));
static VERB: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)^(\S+)(?:\s+(.*))?$"));
const SHORTCUTS: &[(&str, &str)] = &[
    ("find", r"find|find\s+(?:on|in)\s+(?:this\s+|the\s+)?page|(?:open|show)\s+(?:the\s+)?find(?:\s+bar)?|search\s+(?:on\s+)?(?:this|the)\s+page|abr[ea]\s+(?:la\s+)?barra\s+de\s+b[uú]squeda|buscar\s+en\s+(?:la|esta)\s+p[aá]gina"),
    ("back", r"(?:go\s+)?back|go\s+back\s+a\s+page|(?:ir\s+)?atr[aá]s|vuelve\s+atr[aá]s|volver(?:\s+atr[aá]s)?|regresar"),
    ("forward", r"go\s+forward|(?:ir\s+)?adelante|avanzar"),
    ("reload", r"(?:reload|refresh)(?:\s+(?:the|this)\s+page)?|(?:recarga|recargar|actualiza|actualizar)(?:\s+(?:la|esta)\s+p[aá]gina)?"),
    ("new_tab", r"(?:open\s+)?(?:a\s+)?new\s+tab|(?:abr[ea]\s+)?(?:una\s+)?nueva\s+pesta[nñ]a"),
    ("undo", r"undo(?:\s+(?:that|it|this))?|deshac(?:er|e)(?:\s+eso)?"),
];
static SHORTCUT: LazyLock<Regex> = LazyLock::new(|| {
    let alts: Vec<String> = SHORTCUTS.iter().map(|(n, rx)| format!("(?P<{n}>{rx})")).collect();
    re(&format!("(?i)^(?:{})$", alts.join("|")))
});
const BROWSER_ONLY: &[&str] = &["find", "back", "forward", "reload", "new_tab"];
const BROWSER_NAMES: &[&str] = &[
    "chrome", "msedge", "edge", "arc", "orion", "zen", "zen browser", "duckduckgo", "librewolf", "waterfox", "floorp",
    "vivaldi", "sigmaos", "dia", "comet", "thorium", "yandex", "whale", "naver whale", "epiphany", "gnome web", "konqueror",
];
static BROWSER_FAMILY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:google\s+chrome|chromium|microsoft\s+edge|mozilla\s+firefox|firefox|safari|brave(?:\s+browser)?|opera)(?:\s.*)?$")
});
static REPEAT: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^(?:(again|once\s+more|one\s+more\s+time|keep\s+going|keep\s+scrolling|scroll\s+more|more)|((?:a\s+)?(?:little|tiny|bit|wee)(?:\s+bit)?\s+more))$")
});

pub fn is_browser(app: Option<&str>) -> bool {
    let Some(app) = app else { return false };
    let low = app.trim().to_lowercase();
    let name = low.strip_suffix(".exe").unwrap_or(&low).trim();
    BROWSER_NAMES.contains(&name) || BROWSER_FAMILY.is_match(name)
}

fn shortcut_keys(name: &str, platform: &str) -> Vec<String> {
    let mac = platform == "macos";
    let v: Vec<&str> = match name {
        "back" => if mac { vec!["cmd", "["] } else { vec!["alt", "left"] },
        "forward" => if mac { vec!["cmd", "]"] } else { vec!["alt", "right"] },
        _ => {
            let key = match name { "find" => "f", "reload" => "r", "new_tab" => "t", _ => "z" };
            vec![if mac { "cmd" } else { "control" }, key]
        }
    };
    v.into_iter().map(String::from).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Intent {
    pub kind: &'static str,
    pub text: String,
    pub keys: Vec<String>,
    pub dx: i64,
    pub dy: i64,
    pub button: &'static str,
    pub count: i64,
    pub scale: f64,
    pub pages: f64,
}

impl Intent {
    fn new(kind: &'static str) -> Intent {
        Intent { kind, text: String::new(), keys: vec![], dx: 0, dy: 0, button: "left", count: 1, scale: 1.0, pages: 0.0 }
    }
}

fn quoted(s: &str) -> Option<String> {
    let s = s.trim();
    let c: Vec<char> = s.chars().collect();
    if c.len() >= 2 && c[0] == c[c.len() - 1] && "\"'“".contains(c[0]) {
        return Some(c[1..c.len() - 1].iter().collect());
    }
    if c.len() >= 2 && c[0] == '“' && c[c.len() - 1] == '”' {
        return Some(c[1..c.len() - 1].iter().collect());
    }
    None
}

fn sub_ci(s: &str, pat: &str) -> String {
    Regex::new(&format!("(?i){pat}")).unwrap().replace(s, "").into_owned()
}

/// The instant command `text` asks for, or None (send it to the model).
pub fn match_text(text: &str, last_scroll: Option<(f64, i64, i64)>, now: f64, platform: &str, app: Option<&str>) -> Option<Intent> {
    if text.trim().contains('\n') || char_len(text) > MAX_TYPE_CHARS + 16 {
        return None;
    }
    let mut request = POLITE.replace(text.trim(), "").into_owned();
    if let Some(m) = PLEASE_SUFFIX.find(&request) {
        let r = request[..m.start()].trim_end().to_string();
        request = r.strip_suffix(',').map(String::from).unwrap_or(r);
    }
    if let Some(m) = OPEN_RE.captures(&request) {
        let rest = &m[1];
        let q = quoted(rest);
        if q.is_some() || !rest.chars().any(char::is_whitespace) {
            if let Some(link) = instant_link(q.as_deref().unwrap_or(rest)) {
                let mut i = Intent::new("open");
                i.text = link;
                return Some(i);
            }
        }
    }
    let s = request.replace('’', "'");
    let s = s.trim_end_matches([' ', '.', '!']).trim().to_string();
    if s.is_empty() {
        return None;
    }
    let low = s.to_lowercase();
    let vm = VERB.captures(&s)?;
    let verb = vm[1].to_lowercase();
    let rest = vm.get(2).map_or("", |m| m.as_str()).trim().to_string();
    if !s.chars().any(|c| "\"'“”‘«»".contains(c)) {
        let probe = low.trim_start_matches(['¡', '¿']).trim();
        if let Some(c) = SHORTCUT.captures(probe) {
            if let Some((name, _)) = SHORTCUTS.iter().find(|(n, _)| c.name(n).is_some()) {
                if BROWSER_ONLY.contains(name) && !is_browser(app) {
                    return None;
                }
                let mut i = Intent::new("press");
                i.keys = shortcut_keys(name, platform);
                return Some(i);
            }
        }
    }
    if verb == "type" && !rest.is_empty() {
        let body = match quoted(&rest) {
            Some(q) => q,
            None => {
                if ARTICLE.is_match(&rest) || TASKY.is_match(&rest) {
                    return None;
                }
                rest.clone()
            }
        };
        if body.is_empty() || char_len(&body) > MAX_TYPE_CHARS || body.contains('\n') || !printable(&body) {
            return None;
        }
        let mut i = Intent::new("type");
        i.text = body;
        return Some(i);
    }
    if verb == "open" && !rest.is_empty() {
        let name = sub_ci(&rest, r"^(the|my)\s+");
        let name = sub_ci(name.trim(), r"\s(app|application)$");
        let name = sub_ci(name.trim(), r"\sfolder$");
        let name = name.trim().to_string();
        if name.is_empty()
            || char_len(&name) > MAX_OPEN_CHARS
            || name.split_whitespace().count() > 4
            || !OPEN_NAME.is_match(&name)
            || ARTICLE.is_match(&name)
            || TASKY.is_match(&name)
            || ["tab", "window", "it", "this", "that", "up", "a new tab", "new tab"].contains(&name.to_lowercase().as_str())
        {
            return None;
        }
        let mut i = Intent::new("open");
        i.text = name;
        return Some(i);
    }
    if let Some(m) = SCROLL.captures(&low) {
        let sign = if &m[1] == "down" { 1 } else { -1 };
        let mut notches = DEFAULT_NOTCHES;
        if let Some(n) = m.get(2) {
            notches = n.as_str().parse().ok()?;
            if !(1..=MAX_NOTCHES).contains(&notches) {
                return None;
            }
        } else if let Some(w) = m.get(3) {
            let w = w.as_str();
            notches = if w.contains("lot") { 8 } else if w == "more" { DEFAULT_NOTCHES } else { 1 };
        }
        let mut i = Intent::new("scroll");
        i.dy = sign * notches * NOTCH_PX;
        return Some(i);
    }
    if let Some(m) = PAGE_SCROLL.captures(&low) {
        let sign = if &m[1] == "down" { 1.0 } else { -1.0 };
        let mut i = Intent::new("scroll");
        if m.get(2).is_some() {
            i.pages = sign * 0.5;
            return Some(i);
        }
        let w = &m[3];
        let n: i64 = match w {
            "a" | "one" => 1,
            "two" => 2,
            "three" => 3,
            "four" => 4,
            "five" => 5,
            d => d.parse().ok()?,
        };
        if !(1..=MAX_PAGES).contains(&n) {
            return None;
        }
        i.pages = sign * n as f64;
        return Some(i);
    }
    if let Some(m) = PAGE_KEY.captures(&low) {
        let mut i = Intent::new("scroll");
        i.pages = if &m[1] == "down" { 1.0 } else { -1.0 };
        return Some(i);
    }
    if ANOTHER_PAGE.is_match(&low) {
        if let Some((t, dx, dy)) = last_scroll {
            if (0.0..=REPEAT_WINDOW_S).contains(&(now - t)) && (dx != 0 || dy != 0) {
                let mut i = Intent::new("repeat");
                i.dx = dx;
                i.dy = dy;
                return Some(i);
            }
        }
        if low.starts_with("another") && !low.contains("page") && !low.contains("screen") {
            return None;
        }
        let mut i = Intent::new("scroll");
        i.pages = 1.0;
        return Some(i);
    }
    if let Some(m) = TAB.captures(&low) {
        let mut i = Intent::new("press");
        i.keys = if &m[1] == "next" { vec!["control".into(), "tab".into()] } else { vec!["control".into(), "shift".into(), "tab".into()] };
        return Some(i);
    }
    if let Some(m) = ZOOM.captures(&low) {
        let sc = if platform == "macos" { "cmd" } else { "control" };
        let mut i = Intent::new("press");
        i.keys = vec![sc.into(), if &m[1] == "in" { "=" } else { "-" }.into()];
        return Some(i);
    }
    if verb == "press" && !rest.is_empty() {
        let chord = sub_ci(&rest, r"^(the\s+)");
        let chord = sub_ci(&chord, r"\s(key|keys)$");
        let chord = chord.trim().replace('+', " ");
        let words: Vec<&str> = chord.split_whitespace().collect();
        if words.is_empty() || words.len() > 5 {
            return None;
        }
        let keys = parse_combo(&words.join("+"))?;
        let mut i = Intent::new("press");
        i.keys = keys;
        return Some(i);
    }
    if let Some(m) = CLICK.captures(&low) {
        let mut i = Intent::new("click");
        match m.get(1).map(|g| g.as_str()) {
            Some("double") => i.count = 2,
            Some("right") => i.button = "right",
            _ => {}
        }
        return Some(i);
    }
    if let Some(m) = REPEAT.captures(&low) {
        if let Some((t, dx, dy)) = last_scroll {
            if (0.0..=REPEAT_WINDOW_S).contains(&(now - t)) && (dx != 0 || dy != 0) {
                let mut i = Intent::new("repeat");
                i.dx = dx;
                i.dy = dy;
                i.scale = if m.get(2).is_some() { 0.5 } else { 1.0 };
                return Some(i);
            }
        }
    }
    None
}

fn scaled(v: i64, k: f64) -> i64 {
    if v == 0 {
        return 0;
    }
    40.max(py_round(v.abs() as f64 * k)) * v.signum()
}

/// Command lines for `intent` on a `width` x `height` frame; Err is for the user.
pub fn plan(intent: &Intent, width: i64, height: i64, pointer: Option<(i64, i64)>) -> Result<Vec<String>, String> {
    if width <= 0 || height <= 0 {
        return Err("no screen frame yet".into());
    }
    let pointer = pointer.filter(|(x, y)| (0..width).contains(x) && (0..height).contains(y));
    let (x, y) = pointer.unwrap_or((width.div_euclid(2), height.div_euclid(2)));
    Ok(match intent.kind {
        "scroll" => {
            let mut dy = intent.dy;
            if intent.pages != 0.0 {
                let px = NOTCH_PX.max(py_round(intent.pages.abs() * height as f64 * PAGE_FRACTION));
                dy = if intent.pages < 0.0 { -px } else { px };
            }
            vec![format!("scroll {x} {y} {} {dy}", intent.dx)]
        }
        "repeat" => vec![format!("scroll {x} {y} {} {}", scaled(intent.dx, intent.scale), scaled(intent.dy, intent.scale))],
        "press" => vec![format!("press {}", intent.keys.join("+"))],
        "type" => vec![format!("type {}", quote(&intent.text))],
        "open" => {
            if let Some(e) = link_error(&intent.text) {
                return Err(e.into());
            }
            if char_len(&intent.text) > MAX_LINK_CHARS {
                return Err(format!("open address exceeds {MAX_LINK_CHARS} characters"));
            }
            vec![format!("open {}", quote(&intent.text))]
        }
        "click" => {
            if pointer.is_none() {
                return Err("Point at what to click, then hold the talk keys and say “click”: the pointer is not over the screen Freefall sees.".into());
            }
            if intent.count == 2 {
                vec![format!("double {x} {y}")]
            } else {
                vec![format!("click {x} {y}{}", if intent.button == "right" { " right" } else { "" })]
            }
        }
        k => return Err(format!("unknown instant command '{k}'")),
    })
}

/// A global point -> pixels of a frame (meta `region`, else its display), or None.
pub fn pointer_in_frame(gx: f64, gy: f64, meta: &Map<String, Value>, width: i64, height: i64, displays: &Map<String, Value>) -> Option<(i64, i64)> {
    if !(gx.is_finite() && gy.is_finite()) {
        return None;
    }
    let nums = |v: &Value| v.as_array().filter(|a| a.len() == 4 && a.iter().all(|n| n.is_number() && !n.is_boolean())).map(|a| a.iter().map(|n| n.as_f64().unwrap()).collect::<Vec<_>>());
    let (ox, oy, w, h) = if let Some(r) = meta.get("region").and_then(nums) {
        (r[0], r[1], r[2], r[3])
    } else {
        let id = meta.get("display").map(|d| d.to_string())?;
        let d = displays.get(&id)?;
        let o = d.get("origin")?.as_array()?;
        (o.first()?.as_f64()?, o.get(1)?.as_f64()?, d.get("width_pt")?.as_f64()?, d.get("height_pt")?.as_f64()?)
    };
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    let (lx, ly) = (gx - ox, gy - oy);
    if !(0.0 <= lx && lx < w && 0.0 <= ly && ly < h) {
        return None;
    }
    Some(((lx * width as f64 / w) as i64, (ly * height as f64 / h) as i64))
}
