//! Line-command grammar, incremental parser and validation (port of
//! `freefall/commands.py`). One command per line; a line is executed as soon
//! as its newline arrives. Messages and limits match the Python brain.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::draw;
use crate::keys::{is_modifier, normalize_key, parse_combo};
use crate::links::link_error;
use crate::util::{char_len, printable, py_round, repr, split_ws, squash, strip};

pub const BASE_VERBS: &[&str] = &[
    "move", "click", "double", "drag", "scroll", "type", "press", "hold", "release", "wait", "inspect", "say",
    "done", "task", "note", "point", "focus", "open", "ink", "copy",
];

pub fn is_verb(v: &str) -> bool {
    BASE_VERBS.contains(&v) || draw::is_draw_verb(v)
}

pub fn verb_alias(v: &str) -> Option<&'static str> {
    Some(match v {
        "doubleclick" | "double_click" | "dblclick" => "double",
        "rightclick" | "right_click" => "click",
        "mouse_move" | "hover" => "move",
        "key" | "hotkey" | "keypress" => "press",
        "sleep" => "wait",
        "finish" => "done",
        "write" => "type",
        _ => return draw::alias(v),
    })
}

pub const ELEMENT_VERBS: &[&str] = &["el_press", "el_type", "el_focus"];
pub const MUTATING: &[&str] =
    &["click", "double", "drag", "type", "press", "hold", "scroll", "open", "copy", "el_press", "el_type", "el_focus"];
pub const POINTER: &[&str] = &["move", "click", "double", "drag", "scroll", "inspect"];
pub const MAX_STROKES_PER_TURN: usize = 6;
pub const MAX_STROKE_POINTS: usize = 40;
pub const RECT_VERBS: &[&str] = &["inspect", "highlight", "copy"];
pub const STRING_VERBS: &[&str] = &["type", "say", "done", "note", "point", "open"];
pub const MAX_WAIT_MS: i64 = 10_000;
pub const MIN_COPY_PX: i64 = 8;
pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_POINT_CHARS: usize = 200;
pub const MAX_OPEN_CHARS: usize = 200;
pub const MAX_LABEL_CHARS: usize = 120;
pub const MAX_ELEMENT_ID: i64 = 100_000;

pub fn is_mutating(verb: &str) -> bool {
    MUTATING.contains(&verb)
}
pub fn is_show_verb(verb: &str) -> bool {
    verb == "point_at" || verb == "el_point" || draw::is_any_draw_verb(verb)
}
pub fn is_element_ref_verb(verb: &str) -> bool {
    ELEMENT_VERBS.contains(&verb) || verb == "el_point" || draw::is_element_draw_verb(verb)
}
pub fn is_coord_verb(verb: &str) -> bool {
    POINTER.contains(&verb) || matches!(verb, "point_at" | "circle" | "arrow" | "highlight" | "copy")
}
/// Everything Guide mode lets through; anything else (including `open`) is refused.
pub fn is_guide_verb(verb: &str) -> bool {
    matches!(verb, "say" | "done" | "note" | "task" | "wait" | "inspect") || is_show_verb(verb)
}

static ELEMENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^#([0-9]{1,6})\b(.*)$").unwrap());
static PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[-*•>]+\s*|[0-9]+[.)]\s+|`+)?").unwrap());
static CALL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z_]+)\((.*)\)\s*;?$").unwrap());
static VERB_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z_]+)\b(.*)$").unwrap());
pub static NUM_FULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-?[0-9]+(?:\.[0-9]+)?$").unwrap());
static NUM_START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-?[0-9]+(?:\.[0-9]+)?").unwrap());
static POINT_XY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^(-?[0-9]+(?:\.[0-9]+)?)[\s,]+(-?[0-9]+(?:\.[0-9]+)?)(.*)$").unwrap());
static SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s,]+").unwrap());
static CLICK_COUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^x[1-3]$").unwrap());
static TASK_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{1,18}$").unwrap());
static FENCE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").unwrap());

/// Double-quoted, with the escapes `unquote` (and the Swift parser) read.
pub fn quote(text: &str) -> String {
    let s = text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t");
    format!("\"{s}\"")
}

pub const NAME_KEYS: &[&str] = &["title", "label", "placeholder", "help", "id"];

fn str_field<'a>(el: &'a Value, key: &str) -> Option<&'a str> {
    el.get(key).and_then(Value::as_str)
}

/// The element's visible name: title, label, placeholder, help, then id.
pub fn element_name(el: &Value) -> String {
    for k in NAME_KEYS {
        if let Some(v) = str_field(el, k) {
            if !strip(v).is_empty() {
                return strip(v).to_string();
            }
        }
    }
    String::new()
}

/// AXButton -> button, AXTextField -> textfield.
pub fn element_role(el: &Value) -> String {
    let r = match el.get("role") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(v) => py_str(v),
    };
    let r = r.strip_prefix("AX").unwrap_or(&r).to_lowercase();
    if r.is_empty() { "element".into() } else { r }
}

/// `str(value)` for a JSON value, close enough for roles and ids.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

pub fn element_describe(el: &Value) -> String {
    let name = element_name(el);
    if !name.is_empty() {
        return format!("{} {}", element_role(el), quote(crate::util::take(&name, 80)));
    }
    if let Some(a) = str_field(el, "ancestor") {
        if !strip(a).is_empty() {
            return format!("{} in {}", element_role(el), quote(crate::util::take(strip(a), 80)));
        }
    }
    element_role(el)
}

pub fn element_names(el: &Value) -> Vec<String> {
    let mut out: Vec<String> = NAME_KEYS
        .iter()
        .filter_map(|k| str_field(el, k))
        .filter(|v| !strip(v).is_empty())
        .map(|v| strip(v).to_string())
        .collect();
    if out.is_empty() {
        if let Some(a) = str_field(el, "ancestor") {
            if !strip(a).is_empty() {
                out.push(strip(a).to_string());
            }
        }
    }
    out
}

pub fn element_dialog(el: &Value) -> String {
    str_field(el, "dialog").map(|d| strip(d).to_string()).unwrap_or_default()
}

/// The element table the model was shown this turn.
#[derive(Debug, Clone, Default)]
pub struct Elements {
    pub table: Option<String>,
    pub map: HashMap<i64, Value>,
}

impl Elements {
    pub fn get(&self, n: i64) -> Option<&Value> {
        self.map.get(&n).filter(|v| v.is_object())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub verb: String,
    pub args: Map<String, Value>,
    pub raw: String,
    pub index: usize,
    /// The line as the model wrote it, when `raw` was rewritten.
    pub source: Option<String>,
}

impl Command {
    pub fn new(verb: &str, args: Map<String, Value>, raw: impl Into<String>, index: usize) -> Self {
        Self { verb: verb.into(), args, raw: raw.into(), index, source: None }
    }
    pub fn as_written(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.raw)
    }
    pub fn int(&self, key: &str) -> i64 {
        self.args.get(key).and_then(Value::as_i64).unwrap_or(0)
    }
    pub fn str(&self, key: &str) -> &str {
        self.args.get(key).and_then(Value::as_str).unwrap_or("")
    }
    pub fn text(&self) -> &str {
        self.str("text")
    }
    pub fn keys(&self) -> Vec<String> {
        self.args
            .get("keys")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default()
    }
    pub fn element(&self) -> Option<&Value> {
        if is_element_ref_verb(&self.verb) { self.args.get("element") } else { None }
    }
}

pub fn element_text(cmd: &Command) -> String {
    cmd.element().map(element_describe).unwrap_or_default()
}

pub fn describe_command(cmd: &Command) -> String {
    let what = element_text(cmd);
    if what.is_empty() { cmd.raw.clone() } else { format!("{} ({what})", cmd.raw) }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub raw: String,
    pub reason: String,
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Command(Command),
    Rejected(Rejected),
}

fn smart(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '“' | '”' | '„' => '"',
            '‘' | '’' => '\'',
            c => c,
        })
        .collect()
}

fn is_quote(c: char) -> bool {
    c == '"' || c == '\''
}

pub fn unquote(text: &str) -> String {
    let s = strip(text);
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 2 && chars[0] == chars[chars.len() - 1] && is_quote(chars[0]) {
        let inner = &chars[1..chars.len() - 1];
        let mut out = String::new();
        let mut i = 0;
        while i < inner.len() {
            let ch = inner[i];
            if ch == '\\' && i + 1 < inner.len() {
                match inner[i + 1] {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other)
                    }
                }
                i += 2;
                continue;
            }
            out.push(ch);
            i += 1;
        }
        return out;
    }
    s.to_string()
}

pub fn unterminated_quote(text: &str) -> bool {
    let chars: Vec<char> = strip(text).chars().collect();
    if chars.is_empty() || !is_quote(chars[0]) {
        return false;
    }
    let mut i = 1;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == chars[0] {
            return false;
        }
        i += 1;
    }
    true
}

fn is_quoted(s: &str) -> bool {
    let c: Vec<char> = s.chars().collect();
    c.len() >= 2 && is_quote(c[0]) && c[c.len() - 1] == c[0]
}

pub fn clean(line: &str) -> String {
    let s = smart(line);
    let s = strip(&s);
    let s = PREFIX_RE.replace(s, "").into_owned();
    let s = strip(s.trim_end_matches('`')).to_string();
    match CALL_RE.captures(&s) {
        Some(c) => format!("{} {}", &c[1], &c[2]),
        None => s,
    }
}

pub fn number(t: &str) -> Option<i64> {
    if !NUM_FULL.is_match(t) {
        return None;
    }
    let v: f64 = t.parse().ok()?;
    if !(-(2f64.powi(31))..=2f64.powi(31) - 1.0).contains(&v) {
        return None;
    }
    Some(py_round(v))
}

fn nums(tokens: &[&str], n: usize) -> Option<Vec<i64>> {
    if tokens.len() < n {
        return None;
    }
    tokens[..n].iter().map(|t| number(t)).collect()
}

/// An optional quoted label: Some("") when absent, None when malformed.
pub fn label(tail: &str) -> Option<String> {
    let mut tail = strip(tail);
    if let Some(t) = tail.strip_prefix(':') {
        tail = strip(t);
    }
    if tail.is_empty() {
        return Some(String::new());
    }
    if !is_quoted(tail) {
        return None;
    }
    let text = squash(&unquote(tail));
    if char_len(&text) > MAX_LABEL_CHARS || !printable(&text) {
        return None;
    }
    Some(text)
}

fn obj(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn element_line(
    verb: &str,
    verb_raw: &str,
    verb_word: &str,
    rest: &str,
    raw: &str,
    index: usize,
    elements: Option<&Elements>,
) -> Option<Parsed> {
    let bad = |reason: String| Some(Parsed::Rejected(Rejected { raw: raw.into(), reason, index }));
    let Some(m) = ELEMENT_RE.captures(rest) else {
        return if verb_word.starts_with(|c: char| c.is_ascii_uppercase()) {
            None
        } else {
            bad(format!("{verb} needs #N (an element id from the table)"))
        };
    };
    let n: i64 = m[1].parse().unwrap();
    let tail = strip(&m[2]).to_string();
    if !(1..=MAX_ELEMENT_ID).contains(&n) {
        return bad(format!("no element #{n} in the table"));
    }
    let mut text = None;
    let mut lab = None;
    let kind;
    if verb == "point" {
        match label(&tail) {
            Some(l) => lab = Some(l),
            None => return bad("point #N takes an optional quoted label: point #N \"label\"".into()),
        }
        kind = "el_point";
    } else if verb == "press" || verb == "click" {
        if matches!(verb_raw, "rightclick" | "right_click") || !tail.is_empty() {
            return bad("press #N takes no options; use coordinates for right or multiple clicks".into());
        }
        kind = "el_press";
    } else if verb == "focus" {
        if !tail.is_empty() {
            return bad("focus #N takes no options".into());
        }
        kind = "el_focus";
    } else {
        let mut t = tail.as_str();
        if let Some(r) = t.strip_prefix(':') {
            t = strip(r);
        }
        if !is_quoted(t) {
            return bad("type #N needs quoted text: type #N \"text\"".into());
        }
        let s = unquote(t);
        if s.is_empty() {
            return bad("type needs text".into());
        }
        if char_len(&s) > MAX_TYPE_CHARS {
            return bad(format!("type text longer than {MAX_TYPE_CHARS} chars"));
        }
        text = Some(s);
        kind = "el_type";
    }
    let Some(elements) = elements else {
        return bad("no element table this turn; use coordinates".into());
    };
    let Some(el) = elements.get(n) else {
        return bad(format!("no element #{n} in the table"));
    };
    if kind != "el_focus" && kind != "el_point" && el.get("enabled") == Some(&Value::Bool(false)) {
        return bad(format!("element #{n} is disabled"));
    }
    let mut args = obj(vec![
        ("el", json!(n)),
        ("element", el.clone()),
        ("table", elements.table.clone().map(Value::String).unwrap_or(Value::Null)),
    ]);
    let line;
    if kind == "el_point" {
        let l = lab.unwrap_or_default();
        let shown = if l.is_empty() { crate::util::take(&element_name(el), MAX_LABEL_CHARS).to_string() } else { l.clone() };
        args.insert("label".into(), json!(shown));
        line = if l.is_empty() { format!("point #{n}") } else { format!("point #{n} {}", quote(&l)) };
    } else if let Some(t) = text {
        line = format!("type #{n} {}", quote(&t));
        args.insert("text".into(), json!(t));
    } else {
        line = format!("{} #{n}", if kind == "el_focus" { "focus" } else { "press" });
    }
    let mut cmd = Command::new(kind, args, line.clone(), index);
    if raw != line {
        cmd.source = Some(raw.into());
    }
    Some(Parsed::Command(cmd))
}

/// Parse one line. None for blank lines and prose.
pub fn parse_line(
    line: &str,
    width: Option<i64>,
    height: Option<i64>,
    index: usize,
    elements: Option<&Elements>,
) -> Option<Parsed> {
    let s = clean(line);
    if s.is_empty() || s.starts_with('#') || s.starts_with("//") {
        return None;
    }
    let m = VERB_RE.captures(&s)?;
    let verb_word = m.get(1).unwrap().as_str().to_string();
    let mut rest = strip(&m[2]).to_string();
    let verb_raw = verb_word.to_lowercase();
    let mut verb = verb_alias(&verb_raw).map(String::from).unwrap_or_else(|| verb_raw.clone());
    if !is_verb(&verb) {
        return None;
    }
    let raw = s.clone();
    let upper = verb_word.starts_with(|c: char| c.is_ascii_uppercase());
    let bad = |reason: String| Some(Parsed::Rejected(Rejected { raw: raw.clone(), reason, index }));
    let in_bounds = |x: i64, y: i64| match (width, height) {
        (Some(w), Some(h)) => 0 <= x && x < w && 0 <= y && y < h,
        _ => x >= 0 && y >= 0,
    };
    let ok = |verb: &str, args: Map<String, Value>| Some(Parsed::Command(Command::new(verb, args, raw.clone(), index)));

    if verb == "ink" {
        let sub = VERB_RE.captures(&rest);
        let sub_verb = sub
            .as_ref()
            .map(|c| {
                let v = c[1].to_lowercase();
                draw::alias(&v).map(String::from).unwrap_or(v)
            })
            .unwrap_or_default();
        if !draw::is_draw_verb(&sub_verb) {
            return if upper { None } else { bad("ink needs a shape: box, circle, arrow, line, pen, clear...".into()) };
        }
        rest = strip(&sub.unwrap()[2]).to_string();
        verb = sub_verb;
    }

    if verb == "focus" || (matches!(verb.as_str(), "press" | "click" | "type" | "point") && rest.starts_with('#')) {
        return element_line(&verb, &verb_raw, &verb_word, &rest, &raw, index, elements);
    }

    if verb == "point" && NUM_START.is_match(&rest) {
        let xy = POINT_XY.captures(&rest).and_then(|pm| nums(&[&pm[1], &pm[2]], 2).map(|v| (v, pm[3].to_string())));
        let Some((xy, tail)) = xy else {
            return bad("point needs X Y: point X Y \"label\"".into());
        };
        if !in_bounds(xy[0], xy[1]) {
            return bad(format!("point {},{} outside screenshot", xy[0], xy[1]));
        }
        let Some(l) = label(&tail) else {
            return bad("point X Y takes an optional quoted label: point X Y \"label\"".into());
        };
        return ok("point_at", obj(vec![("x", json!(xy[0])), ("y", json!(xy[1])), ("label", json!(l))]));
    }

    if draw::is_draw_verb(&verb) {
        return draw::parse(&verb, &verb_word, &rest, &raw, index, &in_bounds, (width, height), elements);
    }

    if STRING_VERBS.contains(&verb.as_str()) {
        if !is_quoted(&rest) && upper {
            return None;
        }
        let mut r = rest.as_str();
        if let Some(t) = r.strip_prefix(':') {
            r = strip(t);
        }
        if unterminated_quote(r) {
            return bad("unterminated quoted string".into());
        }
        let text = unquote(r);
        if verb == "type" && text.is_empty() {
            return bad("type needs text".into());
        }
        if verb == "type" && char_len(&text) > MAX_TYPE_CHARS {
            return bad(format!("type text longer than {MAX_TYPE_CHARS} chars"));
        }
        if verb == "point" && !(!strip(&text).is_empty() && char_len(&text) <= MAX_POINT_CHARS && printable(&text)) {
            return bad(format!("point needs one short instruction (1-{MAX_POINT_CHARS} printable chars)"));
        }
        if verb == "open" {
            if !(!strip(&text).is_empty() && char_len(&text) <= MAX_OPEN_CHARS && printable(&text)) {
                return bad(format!("open needs an app, folder or link (1-{MAX_OPEN_CHARS} printable chars)"));
            }
            if let Some(e) = link_error(&text) {
                return bad(e.into());
            }
        }
        return ok(&verb, obj(vec![("text", json!(text))]));
    }

    let tokens: Vec<&str> = SPLIT_RE.split(&rest).filter(|t| !t.is_empty()).collect();
    let starts_num = tokens.first().is_some_and(|t| NUM_START.is_match(t));

    match verb.as_str() {
        "move" | "double" => {
            let Some(xy) = nums(&tokens, 2) else {
                return if starts_num { bad(format!("{verb} needs X Y")) } else { None };
            };
            if !in_bounds(xy[0], xy[1]) {
                return bad(format!("point {},{} outside screenshot", xy[0], xy[1]));
            }
            ok(&verb, obj(vec![("x", json!(xy[0])), ("y", json!(xy[1]))]))
        }
        "click" => {
            let Some(xy) = nums(&tokens, 2) else {
                return if starts_num { bad("click needs X Y".into()) } else { None };
            };
            if !in_bounds(xy[0], xy[1]) {
                return bad(format!("point {},{} outside screenshot", xy[0], xy[1]));
            }
            let mut button = if matches!(verb_raw.as_str(), "rightclick" | "right_click") { "right" } else { "left" }.to_string();
            let mut count = 1;
            for t in &tokens[2..] {
                let tl = t.to_lowercase();
                if matches!(tl.as_str(), "left" | "right" | "middle") {
                    button = tl;
                } else if CLICK_COUNT.is_match(&tl) {
                    count = tl[1..].parse().unwrap();
                } else {
                    return bad(format!("unknown click option {}", repr(t)));
                }
            }
            ok(
                "click",
                obj(vec![("x", json!(xy[0])), ("y", json!(xy[1])), ("button", json!(button)), ("count", json!(count))]),
            )
        }
        "drag" => {
            let Some(v) = nums(&tokens, 4) else { return bad("drag needs X1 Y1 X2 Y2".into()) };
            if !(in_bounds(v[0], v[1]) && in_bounds(v[2], v[3])) {
                return bad("drag point outside screenshot".into());
            }
            ok("drag", obj(vec![("x1", json!(v[0])), ("y1", json!(v[1])), ("x2", json!(v[2])), ("y2", json!(v[3]))]))
        }
        "scroll" => {
            let Some(v) = nums(&tokens, 4) else { return bad("scroll needs X Y DX DY".into()) };
            if !in_bounds(v[0], v[1]) {
                return bad("scroll point outside screenshot".into());
            }
            ok("scroll", obj(vec![("x", json!(v[0])), ("y", json!(v[1])), ("dx", json!(v[2])), ("dy", json!(v[3]))]))
        }
        "inspect" => {
            let Some(v) = nums(&tokens, 4) else { return bad("inspect needs X Y W H".into()) };
            if v[2] <= 0 || v[3] <= 0 {
                return bad("inspect needs positive W H".into());
            }
            ok("inspect", obj(vec![("x", json!(v[0])), ("y", json!(v[1])), ("w", json!(v[2])), ("h", json!(v[3]))]))
        }
        "copy" => {
            let Some(v) = nums(&tokens, 4) else { return bad("copy needs X Y W H".into()) };
            if v[2] < MIN_COPY_PX || v[3] < MIN_COPY_PX {
                return bad(format!("copy needs W and H of at least {MIN_COPY_PX}"));
            }
            if !in_bounds(v[0], v[1]) {
                return bad("copy region starts outside screenshot".into());
            }
            ok("copy", obj(vec![("x", json!(v[0])), ("y", json!(v[1])), ("w", json!(v[2])), ("h", json!(v[3]))]))
        }
        "press" => {
            if tokens.is_empty() {
                return bad("press needs KEY[+KEY]".into());
            }
            let combo = if rest.contains('+') { parse_combo(&rest.replace(' ', "")) } else { parse_combo(tokens[0]) };
            match combo {
                Some(c) => ok("press", obj(vec![("keys", json!(c))])),
                None => bad(format!("unknown key in {}", repr(&rest))),
            }
        }
        "hold" | "release" => {
            if tokens.is_empty() {
                return bad(format!("{verb} needs KEY"));
            }
            if tokens[0].to_lowercase() == "mouse" {
                let button = tokens.get(1).map(|b| b.to_lowercase()).unwrap_or_else(|| "left".into());
                if !matches!(button.as_str(), "left" | "right" | "middle") {
                    return bad(format!("unknown mouse button {}", repr(tokens[1])));
                }
                return ok(&verb, obj(vec![("key", json!("mouse")), ("button", json!(button)), ("modifier", json!(false))]));
            }
            match normalize_key(tokens[0]) {
                Some(key) => {
                    let m = is_modifier(&key);
                    ok(&verb, obj(vec![("key", json!(key)), ("modifier", json!(m))]))
                }
                None if verb == "release" && tokens[0].to_lowercase() == "all" => {
                    ok("release", obj(vec![("key", json!("all"))]))
                }
                None => bad(format!("unknown key {}", repr(tokens[0]))),
            }
        }
        "wait" => {
            let Some(v) = nums(&tokens, 1) else { return bad("wait needs MS".into()) };
            if !(0..=MAX_WAIT_MS).contains(&v[0]) {
                return bad(format!("wait must be 0-{MAX_WAIT_MS} ms"));
            }
            ok("wait", obj(vec![("ms", json!(v[0]))]))
        }
        "task" => {
            let (sub, tail) = rest.split_once(' ').unwrap_or((&rest, ""));
            let sub = sub.to_lowercase();
            if sub == "add" {
                if unterminated_quote(tail) {
                    return bad("unterminated quoted string".into());
                }
                let text = unquote(tail);
                if text.is_empty() {
                    return bad("task add needs text".into());
                }
                return ok("task", obj(vec![("op", json!("add")), ("text", json!(text))]));
            }
            if sub == "activate" || sub == "done" {
                let tid = strip(tail).trim_matches('"');
                if !TASK_ID.is_match(tid) {
                    return bad(format!("task {sub} needs a numeric ID"));
                }
                return ok("task", obj(vec![("op", json!(sub)), ("id", json!(tid.parse::<i64>().unwrap()))]));
            }
            bad("task needs add|activate|done".into())
        }
        _ => None,
    }
}

// --------------------------------------------------------------- coordinates
pub const PIXELS: &str = "pixels";
pub const NORM1000: &str = "norm1000";
pub const GRID: i64 = 1000;

pub fn grid_to_px(value: i64, size: i64) -> i64 {
    let v = value.clamp(0, GRID - 1);
    ((v as f64 / GRID as f64 * size as f64) as i64).clamp(0, (size - 1).max(0))
}

pub fn grid_len_to_px(value: i64, size: i64) -> i64 {
    py_round(value.clamp(0, GRID) as f64 / GRID as f64 * size as f64).max(1)
}

pub fn format_command(cmd: &Command) -> String {
    if draw::is_any_draw_verb(&cmd.verb) {
        return draw::format_line(cmd);
    }
    let i = |k: &str| cmd.int(k);
    match cmd.verb.as_str() {
        "move" | "double" => format!("{} {} {}", cmd.verb, i("x"), i("y")),
        "click" => {
            let count = i("count");
            let tail = if count > 1 { format!(" x{count}") } else { String::new() };
            format!("click {} {} {}{tail}", i("x"), i("y"), cmd.str("button"))
        }
        "drag" => format!("drag {} {} {} {}", i("x1"), i("y1"), i("x2"), i("y2")),
        "scroll" => format!("scroll {} {} {} {}", i("x"), i("y"), i("dx"), i("dy")),
        v if RECT_VERBS.contains(&v) => format!("{v} {} {} {} {}", i("x"), i("y"), i("w"), i("h")),
        "point_at" => {
            let l = cmd.str("label");
            format!("point {} {}", i("x"), i("y")) + &if l.is_empty() { String::new() } else { format!(" {}", quote(l)) }
        }
        _ => cmd.raw.clone(),
    }
}

pub fn scale_points(a: &mut Map<String, Value>, width: i64, height: i64) {
    for (kx, ky) in [("x", "y"), ("x1", "y1"), ("x2", "y2")] {
        if let (Some(x), Some(y)) = (a.get(kx).and_then(Value::as_i64), a.get(ky).and_then(Value::as_i64)) {
            a.insert(kx.into(), json!(grid_to_px(x, width)));
            a.insert(ky.into(), json!(grid_to_px(y, height)));
        }
    }
}

pub fn grid_to_frame(cmd: Command, width: i64, height: i64) -> Parsed {
    if draw::is_any_draw_verb(&cmd.verb) {
        return draw::to_frame(cmd, width, height);
    }
    if !is_coord_verb(&cmd.verb) {
        return Parsed::Command(cmd);
    }
    let mut a = cmd.args.clone();
    scale_points(&mut a, width, height);
    if RECT_VERBS.contains(&cmd.verb.as_str()) {
        a.insert("w".into(), json!(grid_len_to_px(cmd.int("w"), width)));
        a.insert("h".into(), json!(grid_len_to_px(cmd.int("h"), height)));
    }
    let mut out = Command { verb: cmd.verb.clone(), args: a, raw: cmd.raw.clone(), index: cmd.index, source: Some(cmd.raw.clone()) };
    out.raw = format_command(&out);
    Parsed::Command(out)
}

/// Feed streamed text; get complete, validated commands back immediately.
#[derive(Debug, Default)]
pub struct LineParser {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub buffer: String,
    pub count: usize,
    pub in_fence: bool,
    pub prose: Vec<String>,
    pub norm1000: bool,
    pub elements: Option<Elements>,
}

impl LineParser {
    pub fn new(width: Option<i64>, height: Option<i64>, space: &str, elements: Option<Elements>) -> Result<Self, String> {
        if space != PIXELS && space != NORM1000 {
            return Err(format!("unknown coordinate space {}; use one of ('pixels', 'norm1000')", repr(space)));
        }
        let norm = space == NORM1000;
        if norm && !matches!((width, height), (Some(w), Some(h)) if w > 0 && h > 0) {
            return Err(format!(
                "norm1000 needs the frame width and height, got {}x{}",
                width.map_or("None".into(), |v| v.to_string()),
                height.map_or("None".into(), |v| v.to_string())
            ));
        }
        Ok(Self { width, height, norm1000: norm, elements, ..Default::default() })
    }

    pub fn feed(&mut self, chunk: &str) -> Vec<Parsed> {
        self.buffer.push_str(chunk);
        let mut out = Vec::new();
        while let Some(i) = self.buffer.find('\n') {
            let line: String = self.buffer[..i].to_string();
            self.buffer.drain(..=i);
            out.extend(self.line(&line));
        }
        out
    }

    pub fn flush(&mut self) -> Vec<Parsed> {
        let line = std::mem::take(&mut self.buffer);
        if strip(&line).is_empty() { Vec::new() } else { self.line(&line) }
    }

    fn line(&mut self, line: &str) -> Vec<Parsed> {
        let stripped = strip(line).to_string();
        let mut line = line.to_string();
        if stripped.starts_with("```") {
            self.in_fence = !self.in_fence;
            let rest = strip(stripped.trim_start_matches('`')).to_string();
            if rest.is_empty() || (FENCE_TAG.is_match(&rest) && !is_verb(&rest.to_lowercase())) {
                return Vec::new();
            }
            line = rest;
        }
        let p = if self.norm1000 {
            match parse_line(&line, Some(GRID + 1), Some(GRID + 1), self.count, self.elements.as_ref()) {
                Some(Parsed::Command(c)) => Some(grid_to_frame(c, self.width.unwrap(), self.height.unwrap())),
                other => other,
            }
        } else {
            parse_line(&line, self.width, self.height, self.count, self.elements.as_ref())
        };
        match p {
            None => {
                if !stripped.is_empty() {
                    self.prose.push(stripped);
                }
                Vec::new()
            }
            Some(p) => {
                self.count += 1;
                vec![p]
            }
        }
    }
}

pub fn parse_all(text: &str, width: Option<i64>, height: Option<i64>, space: &str, elements: Option<Elements>) -> Vec<Parsed> {
    let mut p = LineParser::new(width, height, space, elements).expect("space");
    let mut out = p.feed(text);
    out.extend(p.flush());
    out
}

/// Convention by model id, for adapters that serve many vendors' models.
pub fn model_space(model: &str) -> &'static str {
    let model = model.to_lowercase();
    let name = model.rsplit('/').next().unwrap_or(&model);
    static QWEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^qwen3-vl(?:$|[:-])").unwrap());
    if QWEN.is_match(name) || model.contains("gemini") { NORM1000 } else { PIXELS }
}

#[allow(dead_code)]
pub fn split_words(s: &str) -> Vec<&str> {
    split_ws(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(line: &str) -> Command {
        match parse_line(line, Some(1280), Some(800), 0, None) {
            Some(Parsed::Command(c)) => c,
            other => panic!("{line}: {other:?}"),
        }
    }
    fn rej(line: &str) -> String {
        match parse_line(line, Some(1280), Some(800), 0, None) {
            Some(Parsed::Rejected(r)) => r.reason,
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn grammar() {
        assert_eq!(cmd("click 10 20").args["button"], "left");
        assert_eq!(cmd("- click(10, 20)").raw, "click 10, 20");
        assert_eq!(cmd("rightclick 5 5").args["button"], "right");
        assert_eq!(cmd("click 5 5 x2").args["count"], 2);
        assert_eq!(rej("click 5 5 x4"), "unknown click option 'x4'");
        assert_eq!(rej("click 5000 5"), "point 5000,5 outside screenshot");
        assert_eq!(cmd("type “hi”").text(), "hi");
        assert!(parse_line("Type the query into the box", None, None, 0, None).is_none());
        assert_eq!(rej("type \"oops"), "unterminated quoted string");
        assert_eq!(cmd("press cmd+shift+t").keys(), vec!["cmd", "shift", "t"]);
        assert_eq!(rej("press nosuchkey"), "unknown key in 'nosuchkey'");
        assert_eq!(cmd("wait 500").int("ms"), 500);
        assert_eq!(rej("wait 50000"), "wait must be 0-10000 ms");
        assert_eq!(cmd("task add \"x\"").str("op"), "add");
        assert_eq!(rej("press #3"), "no element table this turn; use coordinates");
        assert_eq!(cmd("point 3 4 \"here\"").verb, "point_at");
        assert_eq!(cmd("click 2.5 3.5").int("x"), 2);
        assert_eq!(cmd("click 2.5 3.5").int("y"), 4);
    }

    #[test]
    fn streaming() {
        let mut p = LineParser::new(Some(100), Some(100), PIXELS, None).unwrap();
        assert!(p.feed("clic").is_empty());
        assert_eq!(p.feed("k 1 2\nsay \"x\"").len(), 1);
        assert_eq!(p.flush().len(), 1);
        let mut g = LineParser::new(Some(2000), Some(1000), NORM1000, None).unwrap();
        let out = g.feed("click 500 500\n");
        let Parsed::Command(c) = &out[0] else { panic!() };
        assert_eq!((c.int("x"), c.int("y")), (1000, 500));
        assert_eq!(c.as_written(), "click 500 500");
    }
}
