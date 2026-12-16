//! Draw lines: shapes, ink and the answer card on the client's overlay
//! (port of `freefall/draw.py`).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::commands::{
    Command, Elements, Parsed, Rejected, grid_len_to_px, grid_to_px, number, quote, unquote,
};
use crate::util::{char_len, printable, py_round, py_space, repr, squash, strip};

pub const SHAPES: &[&str] = &[
    "box", "highlight", "circle", "ellipse", "line", "arrow", "stroke", "step", "label", "card", "text", "pen",
    "marker", "erase", "answer",
];
pub const ELEMENT_SHAPES: &[&str] = &["box", "highlight", "circle", "ellipse", "arrow", "step", "label", "card", "answer"];

pub fn is_draw_verb(v: &str) -> bool {
    SHAPES.contains(&v) || v == "clear"
}
pub fn is_element_draw_verb(v: &str) -> bool {
    v.strip_prefix("el_").is_some_and(|s| ELEMENT_SHAPES.contains(&s))
}
pub fn is_any_draw_verb(v: &str) -> bool {
    is_draw_verb(v) || is_element_draw_verb(v)
}
pub fn alias(v: &str) -> Option<&'static str> {
    Some(match v {
        "rect" | "rectangle" => "box",
        "oval" => "ellipse",
        "polyline" => "stroke",
        "highlighter" => "marker",
        "badge" => "step",
        "eraser" => "erase",
        "callout" => "card",
        _ => return None,
    })
}

pub const MAX_LABEL: usize = 120;
pub const MAX_TEXT: usize = 120;
pub const MAX_CARD: usize = 600;
pub const MAX_ANSWER: usize = 4000;
pub const MAX_STROKE_POINTS: usize = 48;
pub const MAX_INK_MOVES: usize = 64;
pub const MAX_STEP: i64 = 99;
pub const MAX_WIDTH: i64 = 24;
pub const MIN_SPEED: i64 = 50;
pub const MAX_SPEED: i64 = 4000;
pub const COLORS: &[&str] = &[
    "red", "orange", "yellow", "green", "mint", "teal", "cyan", "blue", "indigo", "purple", "pink", "brown", "gray",
    "white", "black",
];
pub const REFUSED_ICONS: &[&str] = &["apple.logo", "applelogo"];
pub const MIN_ALPHA: u32 = 0x40;

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,24}$").unwrap());
static HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$").unwrap());
static ICON_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9.]{1,48}$").unwrap());
static ASKS_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:enter|type|give|send|share|tell|provide|paste|input|write|re-?enter|confirm|submit|say|read out|what(?:'s| is))\b[^.\n]{0,30}?\b(?:password|passcode|passphrase|pin|(?:verification|security|one[- ]time|2fa|login|sms|authentication) code)s?\b",
    )
    .unwrap()
});
static MD_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]\n]*)\]\(([^)\n]*)\)").unwrap());
static AUTOLINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<([a-zA-Z][a-zA-Z0-9+.-]*:[^>\s]*)>").unwrap());
static ELEM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#([0-9]{1,6})$").unwrap());
static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|[^\s,"']+)"#).unwrap());

pub fn asks_for_secret(text: &str) -> bool {
    ASKS_SECRET.is_match(text)
}

pub fn strip_links(text: &str) -> String {
    let t = MD_LINK.replace_all(text, "$1");
    AUTOLINK.replace_all(&t, "$1").into_owned()
}

fn num_count(verb: &str) -> Option<usize> {
    Some(match verb {
        "box" | "highlight" | "ellipse" | "line" | "arrow" => 4,
        "circle" => 3,
        "label" | "card" | "text" => 2,
        _ => return None,
    })
}

fn needs(verb: &str) -> &'static str {
    match verb {
        "box" => "box needs X Y W H or #N",
        "highlight" => "highlight needs X Y W H",
        "ellipse" => "ellipse needs X Y W H or #N",
        "circle" => "circle needs X Y R",
        "line" => "line needs X1 Y1 X2 Y2",
        "arrow" => "arrow needs X1 Y1 X2 Y2",
        "label" => "label needs X Y \"text\" or #N \"text\"",
        "card" => "card needs X Y \"text\" or #N \"text\"",
        "text" => "text needs X Y \"text\"",
        "stroke" => "stroke needs 2-48 points: X1 Y1 X2 Y2 ...",
        "pen" => "pen needs X Y then moves DX DY",
        "marker" => "marker needs X Y then moves DX DY",
        "step" => "step needs K X Y or K #N",
        "erase" => "erase needs @id or X Y W H",
        "answer" => "answer needs \"text\" (answer \"...\", answer #N \"...\", answer X Y \"...\")",
        _ => "",
    }
}

const LABELED: &[&str] = &["box", "highlight", "circle", "ellipse", "arrow", "step"];
const NEEDS_TEXT: &[&str] = &["label", "card", "text", "answer"];
const WIDTHS: &[&str] = &["line", "arrow", "stroke", "pen", "marker", "box", "highlight", "circle", "ellipse"];
const ICONS: &[&str] = &["label", "card", "step", "answer"];
const PACED: &[&str] = &["stroke", "pen", "marker"];

/// Split on spaces and commas outside quotes. A quote that never closes is an error.
pub fn tokens(rest: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut s = rest;
    loop {
        s = s.trim_start_matches(|c: char| py_space(c) || c == ',');
        if s.is_empty() {
            return Ok(out);
        }
        match TOKEN_RE.find(s) {
            Some(m) => {
                out.push(m.as_str().to_string());
                s = &s[m.end()..];
            }
            None => return Err("unterminated quoted string".into()),
        }
    }
}

fn quoted(t: &str) -> bool {
    let c: Vec<char> = t.chars().collect();
    c.len() >= 2 && (c[0] == '"' || c[0] == '\'') && c[c.len() - 1] == c[0]
}

fn text_of_token(raw: &str, verb: &str) -> Result<String, String> {
    let mut text = unquote(raw);
    if verb == "card" || verb == "answer" {
        let limit = if verb == "card" { MAX_CARD } else { MAX_ANSWER };
        text = strip(&text).to_string();
        if text.is_empty() {
            return Err(format!("{verb} needs text"));
        }
        if char_len(&text) > limit {
            return Err(format!("{verb} text longer than {limit} chars"));
        }
        if text.chars().any(|c| !(printable(&c.to_string()) || c == '\n' || c == '\t')) {
            return Err(format!("{verb} text has control characters"));
        }
        text = strip_links(&text);
    } else {
        text = squash(&text);
        let limit = if verb == "text" { MAX_TEXT } else { MAX_LABEL };
        if NEEDS_TEXT.contains(&verb) && text.is_empty() {
            return Err(format!("{verb} needs text"));
        }
        if char_len(&text) > limit || !printable(&text) {
            return Err(format!("{verb} text must be 1-{limit} printable chars on one line"));
        }
    }
    if asks_for_secret(&text) {
        return Err(format!("{verb} text asks for a password or code: Freefall never asks for one on screen"));
    }
    Ok(text)
}

fn options(verb: &str, opts: &[String]) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for o in opts {
        let (key, eq, value) = match o.split_once('=') {
            Some((k, v)) => (k.to_lowercase(), true, v.to_string()),
            None => (o.to_lowercase(), false, String::new()),
        };
        if o.starts_with('@') || (key == "id" && eq) {
            let name = if o.starts_with('@') { o[1..].to_string() } else { value };
            if !ID_RE.is_match(&name) {
                return Err(format!("bad id {}: 1-24 letters, digits, - or _", repr(o)));
            }
            out.insert("id".into(), json!(name));
        } else if key == "keep" && !eq {
            out.insert("keep".into(), json!(true));
        } else if key == "straight" && !eq && verb == "arrow" {
            out.insert("straight".into(), json!(true));
        } else if ((key == "color" || key == "colour") && eq) || (!eq && COLORS.contains(&key.as_str())) {
            let c = if eq { value } else { key.clone() };
            if COLORS.contains(&c.to_lowercase().as_str()) {
                out.insert("color".into(), json!(c.to_lowercase()));
            } else if HEX_RE.is_match(&c) {
                if c.len() == 9 && u32::from_str_radix(&c[7..], 16).unwrap() < MIN_ALPHA {
                    return Err(format!("color {} is nearly invisible: alpha at least {MIN_ALPHA:02x}", repr(&c)));
                }
                out.insert("color".into(), json!(c.to_lowercase()));
            } else {
                return Err(format!(
                    "unknown color {}: use a name ({}...) or #RRGGBB",
                    repr(&c),
                    COLORS[..6].join(", ")
                ));
            }
        } else if key == "icon" && eq && ICONS.contains(&verb) {
            if !ICON_RE.is_match(&value) {
                return Err(format!("bad icon {}: an SF Symbol name like star.fill", repr(&value)));
            }
            if REFUSED_ICONS.contains(&value.as_str()) {
                return Err(format!("icon {} is not allowed: a drawing never wears the system's marks", repr(&value)));
            }
            out.insert("icon".into(), json!(value));
        } else if key == "width" && eq && WIDTHS.contains(&verb) {
            match number(&value) {
                Some(w) if (1..=MAX_WIDTH).contains(&w) => {
                    out.insert("width".into(), json!(w));
                }
                _ => return Err(format!("width must be 1-{MAX_WIDTH}")),
            }
        } else if key == "speed" && eq && PACED.contains(&verb) {
            let s = match value.to_lowercase().as_str() {
                "slow" => Some(300),
                "normal" => Some(700),
                "fast" => Some(1600),
                _ => number(&value),
            };
            match s {
                Some(s) if (MIN_SPEED..=MAX_SPEED).contains(&s) => {
                    out.insert("speed".into(), json!(s));
                }
                _ => return Err(format!("speed must be slow, normal, fast or {MIN_SPEED}-{MAX_SPEED}")),
            }
        } else {
            return Err(format!("unknown {verb} option {}", repr(o)));
        }
    }
    Ok(out)
}

/// One draw line, or None for prose ("Label the field", "Step 1: open it").
#[allow(clippy::too_many_arguments)]
pub fn parse(
    verb: &str,
    verb_word: &str,
    rest: &str,
    raw: &str,
    index: usize,
    in_bounds: &dyn Fn(i64, i64) -> bool,
    size: (Option<i64>, Option<i64>),
    elements: Option<&Elements>,
) -> Option<Parsed> {
    let prose_ok = verb_word.starts_with(|c: char| c.is_uppercase());
    let bad = |reason: String| {
        if prose_ok { None } else { Some(Parsed::Rejected(Rejected { raw: raw.into(), reason, index })) }
    };
    if verb == "clear" {
        if !rest.is_empty() {
            return None;
        }
        let mut c = Command::new("clear", Map::new(), "clear", index);
        if raw != "clear" {
            c.source = Some(raw.into());
        }
        return Some(Parsed::Command(c));
    }
    let mut toks = match tokens(rest) {
        Ok(t) => t,
        Err(e) => return bad(e),
    };
    if verb == "answer" && toks.first().is_some_and(|t| t.starts_with(':')) {
        toks[0] = toks[0][1..].to_string();
        if toks[0].is_empty() {
            toks.remove(0);
        }
    }
    let first = toks.first().cloned().unwrap_or_default();
    let mut starts = !first.is_empty()
        && (number(&first).is_some()
            || ELEM_RE.is_match(&first)
            || quoted(&first)
            || (verb == "erase" && first.starts_with('@')));
    if verb == "answer" && !toks.is_empty() && !starts && !prose_ok {
        let body = strip(rest.trim_start_matches(':')).replace('"', "\\\"");
        toks = vec![format!("\"{body}\"")];
        starts = true;
    }
    if !starts {
        return None;
    }
    let mut args = Map::new();
    let mut i = 0;
    let mut element = None;
    let mut nums: Vec<i64> = Vec::new();
    if verb == "step" {
        let Some(k) = number(&first) else { return bad(needs("step").into()) };
        if !(1..=MAX_STEP).contains(&k) {
            return bad(format!("step number must be 1-{MAX_STEP}"));
        }
        args.insert("n".into(), json!(k));
        i = 1;
    }
    if let Some(m) = toks.get(i).and_then(|t| ELEM_RE.captures(t)) {
        if !ELEMENT_SHAPES.contains(&verb) {
            return bad(format!("{verb} takes coordinates, not #N"));
        }
        element = Some(m[1].parse::<i64>().unwrap());
        i += 1;
    } else {
        while let Some(v) = toks.get(i).and_then(|t| number(t)) {
            nums.push(v);
            i += 1;
        }
    }
    let mut text = None;
    if toks.get(i).is_some_and(|t| quoted(t)) {
        match text_of_token(&toks[i], verb) {
            Ok(t) => text = Some(t),
            Err(e) => return bad(e),
        }
        if !LABELED.contains(&verb) && !NEEDS_TEXT.contains(&verb) {
            return bad(format!("{verb} takes no text"));
        }
        i += 1;
    }
    let opts = match options(verb, &toks[i.min(toks.len())..]) {
        Ok(o) => o,
        Err(e) => return bad(e),
    };
    if NEEDS_TEXT.contains(&verb) && text.is_none() {
        return bad(needs(verb).into());
    }
    let (w, h) = size;
    let kind;
    if let Some(el_id) = element {
        let Some(elements) = elements else { return bad("no element table this turn; use coordinates".into()) };
        let Some(el) = elements.get(el_id) else { return bad(format!("no element #{el_id} in the table")) };
        args.insert("el".into(), json!(el_id));
        args.insert("element".into(), el.clone());
        args.insert("table".into(), elements.table.clone().map(Value::String).unwrap_or(Value::Null));
        kind = format!("el_{verb}");
    } else {
        kind = verb.to_string();
        let n = nums.len();
        if let Some(c) = num_count(verb) {
            if n != c {
                return bad(needs(verb).into());
            }
        } else if verb == "step" {
            if n != 2 {
                return bad(needs("step").into());
            }
        } else if verb == "stroke" {
            if n % 2 != 0 || !(4..=2 * MAX_STROKE_POINTS).contains(&n) {
                return bad(needs("stroke").into());
            }
        } else if verb == "pen" || verb == "marker" {
            if n % 2 != 0 || !(4..=2 + 2 * MAX_INK_MOVES).contains(&n) {
                return bad(format!("{verb} needs X Y then 1-{MAX_INK_MOVES} moves DX DY"));
            }
        } else if verb == "erase" {
            if n == 0 && opts.contains_key("id") && opts.len() == 1 {
            } else if n != 4 || !opts.is_empty() {
                return bad(needs("erase").into());
            }
        } else if verb == "answer" && n != 0 && n != 2 {
            return bad(needs("answer").into());
        }
        if matches!(verb, "box" | "highlight" | "ellipse") || (verb == "erase" && n == 4) {
            let (x, y, bw, bh) = (nums[0], nums[1], nums[2], nums[3]);
            if !in_bounds(x, y) {
                return bad(format!("{verb} corner {x},{y} outside screenshot"));
            }
            if bw <= 0 || bh <= 0 {
                return bad(format!("{verb} needs positive W H"));
            }
            if let (Some(w), Some(h)) = (w, h) {
                if x + bw > w || y + bh > h {
                    return bad(format!("{verb} {x},{y} {bw}x{bh} runs outside screenshot"));
                }
            }
            for (k, v) in [("x", x), ("y", y), ("w", bw), ("h", bh)] {
                args.insert(k.into(), json!(v));
            }
        } else if verb == "circle" {
            let (x, y, r) = (nums[0], nums[1], nums[2]);
            if !in_bounds(x, y) {
                return bad(format!("circle centre {x},{y} outside screenshot"));
            }
            if r <= 0 {
                return bad("circle needs a positive R".into());
            }
            if let (Some(w), Some(h)) = (w, h) {
                if r > w.max(h) {
                    return bad("circle R larger than the screenshot".into());
                }
            }
            for (k, v) in [("x", x), ("y", y), ("r", r)] {
                args.insert(k.into(), json!(v));
            }
        } else if verb == "line" || verb == "arrow" {
            let (x1, y1, x2, y2) = (nums[0], nums[1], nums[2], nums[3]);
            if !(in_bounds(x1, y1) && in_bounds(x2, y2)) {
                return bad(format!("{verb} point outside screenshot"));
            }
            if (x1, y1) == (x2, y2) {
                return bad(format!("{verb} needs two different points"));
            }
            for (k, v) in [("x1", x1), ("y1", y1), ("x2", x2), ("y2", y2)] {
                args.insert(k.into(), json!(v));
            }
        } else if verb == "stroke" {
            let pts: Vec<[i64; 2]> = nums.chunks(2).map(|c| [c[0], c[1]]).collect();
            if !pts.iter().all(|p| in_bounds(p[0], p[1])) {
                return bad("stroke point outside screenshot".into());
            }
            args.insert("pts".into(), json!(pts));
        } else if verb == "pen" || verb == "marker" {
            let (x, y) = (nums[0], nums[1]);
            let moves: Vec<[i64; 2]> = nums[2..].chunks(2).map(|c| [c[0], c[1]]).collect();
            if !in_bounds(x, y) {
                return bad(format!("{verb} start {x},{y} outside screenshot"));
            }
            let (mut cx, mut cy) = (x, y);
            for m in &moves {
                cx += m[0];
                cy += m[1];
                if !in_bounds(cx, cy) {
                    return bad(format!("{verb} runs outside screenshot at {cx},{cy}"));
                }
            }
            args.insert("x".into(), json!(x));
            args.insert("y".into(), json!(y));
            args.insert("moves".into(), json!(moves));
        } else if n == 2 {
            let (x, y) = (nums[0], nums[1]);
            if !in_bounds(x, y) {
                return bad(format!("{verb} {x},{y} outside screenshot"));
            }
            args.insert("x".into(), json!(x));
            args.insert("y".into(), json!(y));
        }
    }
    if let Some(t) = text {
        args.insert(if NEEDS_TEXT.contains(&verb) { "text" } else { "label" }.into(), json!(t));
    }
    for (k, v) in opts {
        args.insert(k, v);
    }
    let mut cmd = Command::new(&kind, args, raw, index);
    cmd.raw = format_line(&cmd);
    if cmd.raw != raw {
        cmd.source = Some(raw.into());
    }
    Some(Parsed::Command(cmd))
}

pub fn base_verb(verb: &str) -> &str {
    if is_element_draw_verb(verb) { &verb[3..] } else { verb }
}

fn i(a: &Map<String, Value>, k: &str) -> String {
    a.get(k).map(|v| v.to_string()).unwrap_or_default()
}

/// Canonical text of a draw line (what the client parses).
pub fn format_line(cmd: &Command) -> String {
    let a = &cmd.args;
    let verb = base_verb(&cmd.verb);
    let mut parts = vec![verb.to_string()];
    if verb == "step" {
        parts.push(i(a, "n"));
    }
    if a.contains_key("el") {
        parts.push(format!("#{}", i(a, "el")));
    } else if matches!(verb, "box" | "highlight" | "ellipse" | "erase") && a.contains_key("w") {
        parts.extend(["x", "y", "w", "h"].iter().map(|k| i(a, k)));
    } else if verb == "circle" {
        parts.extend(["x", "y", "r"].iter().map(|k| i(a, k)));
    } else if verb == "line" || verb == "arrow" {
        parts.extend(["x1", "y1", "x2", "y2"].iter().map(|k| i(a, k)));
    } else if verb == "stroke" {
        for p in a["pts"].as_array().unwrap() {
            for v in p.as_array().unwrap() {
                parts.push(v.to_string());
            }
        }
    } else if verb == "pen" || verb == "marker" {
        parts.push(i(a, "x"));
        parts.push(i(a, "y"));
        for m in a["moves"].as_array().unwrap() {
            for v in m.as_array().unwrap() {
                parts.push(v.to_string());
            }
        }
    } else if a.contains_key("x") {
        parts.push(i(a, "x"));
        parts.push(i(a, "y"));
    }
    for key in ["label", "text"] {
        if let Some(s) = a.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                parts.push(quote(s));
            }
        }
    }
    if let Some(id) = a.get("id").and_then(Value::as_str) {
        parts.push(format!("@{id}"));
    }
    if let Some(c) = a.get("color").and_then(Value::as_str) {
        parts.push(format!("color={c}"));
    }
    if let Some(c) = a.get("icon").and_then(Value::as_str) {
        parts.push(format!("icon={c}"));
    }
    if a.contains_key("width") {
        parts.push(format!("width={}", i(a, "width")));
    }
    if a.contains_key("speed") {
        parts.push(format!("speed={}", i(a, "speed")));
    }
    if a.get("straight") == Some(&Value::Bool(true)) {
        parts.push("straight".into());
    }
    if a.get("keep") == Some(&Value::Bool(true)) {
        parts.push("keep".into());
    }
    parts.join(" ")
}

/// A draw line written on the 0-1000 grid, in frame pixels.
pub fn to_frame(cmd: Command, width: i64, height: i64) -> Parsed {
    if !is_draw_verb(&cmd.verb) {
        return Parsed::Command(cmd);
    }
    let mut a = cmd.args.clone();
    crate::commands::scale_points(&mut a, width, height);
    fn g(a: &Map<String, Value>, k: &str) -> i64 {
        a.get(k).and_then(Value::as_i64).unwrap_or(0)
    }
    if (cmd.verb == "line" || cmd.verb == "arrow") && (g(&a, "x1"), g(&a, "y1")) == (g(&a, "x2"), g(&a, "y2")) {
        return Parsed::Rejected(Rejected {
            raw: cmd.as_written().into(),
            reason: format!("{} needs two different points in pixels", cmd.verb),
            index: cmd.index,
        });
    }
    if a.contains_key("w") {
        let (x, y) = (g(&a, "x"), g(&a, "y"));
        let w = grid_len_to_px(cmd.int("w"), width).min(width - x);
        let h = grid_len_to_px(cmd.int("h"), height).min(height - y);
        a.insert("w".into(), json!(w));
        a.insert("h".into(), json!(h));
    }
    if a.contains_key("r") {
        a.insert("r".into(), json!(grid_len_to_px(cmd.int("r"), py_round((width + height) as f64 / 2.0))));
    }
    if let Some(pts) = cmd.args.get("pts").and_then(Value::as_array) {
        let scaled: Vec<[i64; 2]> = pts
            .iter()
            .map(|p| {
                let p = p.as_array().unwrap();
                [grid_to_px(p[0].as_i64().unwrap(), width), grid_to_px(p[1].as_i64().unwrap(), height)]
            })
            .collect();
        a.insert("pts".into(), json!(scaled));
    }
    if let Some(moves) = cmd.args.get("moves").and_then(Value::as_array) {
        let (mut gx, mut gy) = (cmd.int("x"), cmd.int("y"));
        let (mut x, mut y) = (g(&a, "x"), g(&a, "y"));
        let mut out = Vec::new();
        for m in moves {
            let m = m.as_array().unwrap();
            gx += m[0].as_i64().unwrap();
            gy += m[1].as_i64().unwrap();
            let (nx, ny) = (grid_to_px(gx, width), grid_to_px(gy, height));
            out.push([nx - x, ny - y]);
            x = nx;
            y = ny;
        }
        if !out.iter().any(|m| m[0] != 0 || m[1] != 0) {
            return Parsed::Rejected(Rejected {
                raw: cmd.as_written().into(),
                reason: format!("{} needs a path longer than one pixel", cmd.verb),
                index: cmd.index,
            });
        }
        a.insert("moves".into(), json!(out));
    }
    let mut out = Command {
        verb: cmd.verb.clone(),
        args: a,
        raw: cmd.raw.clone(),
        index: cmd.index,
        source: Some(cmd.source.clone().unwrap_or_else(|| cmd.raw.clone())),
    };
    out.raw = format_line(&out);
    Parsed::Command(out)
}

/// True for the four v1 ink lines with nothing new on them: every client draws these.
pub fn is_legacy(cmd: &Command) -> bool {
    let keys: &[&str] = match cmd.verb.as_str() {
        "circle" => &["x", "y", "r"],
        "arrow" => &["x1", "y1", "x2", "y2"],
        "highlight" => &["x", "y", "w", "h"],
        "clear" => &[],
        _ => return false,
    };
    cmd.args.keys().all(|k| keys.contains(&k.as_str()))
}

pub fn text_of(cmd: &Command) -> String {
    let t = cmd.str("text");
    if !t.is_empty() { t.into() } else { cmd.str("label").into() }
}

/// What the brain lets a model draw, before any line reaches the client.
#[derive(Debug, Clone)]
pub struct DrawBudget {
    pub per_turn: usize,
    pub per_window: usize,
    pub window_s: f64,
    pub max_kept: usize,
    pub answers_per_turn: usize,
    pub times: Vec<f64>,
    pub turn_count: usize,
    pub turn_answers: usize,
    pub kept: BTreeSet<String>,
    pub kept_anonymous: usize,
}

impl Default for DrawBudget {
    fn default() -> Self {
        Self {
            per_turn: 12,
            per_window: 24,
            window_s: 10.0,
            max_kept: 8,
            answers_per_turn: 2,
            times: Vec::new(),
            turn_count: 0,
            turn_answers: 0,
            kept: BTreeSet::new(),
            kept_anonymous: 0,
        }
    }
}

impl DrawBudget {
    pub fn new_turn(&mut self) {
        self.turn_count = 0;
        self.turn_answers = 0;
    }

    pub fn check(&mut self, cmd: &Command, now: f64) -> Option<String> {
        let verb = base_verb(&cmd.verb);
        if verb == "clear" {
            self.kept.clear();
            self.kept_anonymous = 0;
            return None;
        }
        if verb == "erase" {
            if let Some(id) = cmd.args.get("id").and_then(Value::as_str) {
                self.kept.remove(id);
            }
            return None;
        }
        self.times.retain(|t| now - t < self.window_s);
        if self.turn_count >= self.per_turn {
            return Some(format!("too many drawings this turn (at most {}); clear or erase first", self.per_turn));
        }
        if self.times.len() >= self.per_window {
            return Some(format!("drawing too fast (at most {} in {:.0} s)", self.per_window, self.window_s));
        }
        if verb == "answer" && self.turn_answers >= self.answers_per_turn {
            return Some(format!("at most {} answer cards per turn", self.answers_per_turn));
        }
        let id = cmd.args.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
        if cmd.args.get("keep") == Some(&Value::Bool(true)) {
            let known = id.as_ref().is_some_and(|n| self.kept.contains(n));
            if !known && self.kept.len() + self.kept_anonymous >= self.max_kept {
                return Some(format!("at most {} kept drawings; erase or clear first", self.max_kept));
            }
            match id {
                Some(n) => {
                    self.kept.insert(n);
                }
                None => self.kept_anonymous += 1,
            }
        } else if let Some(n) = id {
            self.kept.remove(&n);
        }
        self.turn_count += 1;
        if verb == "answer" {
            self.turn_answers += 1;
        }
        self.times.push(now);
        None
    }

    pub fn cleared(&mut self) {
        self.kept.clear();
        self.kept_anonymous = 0;
    }

    pub fn release(&mut self, cmd: &Command) {
        if cmd.args.get("keep") != Some(&Value::Bool(true)) || matches!(base_verb(&cmd.verb), "clear" | "erase") {
            return;
        }
        match cmd.args.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(id) => {
                self.kept.remove(id);
            }
            None => self.kept_anonymous = self.kept_anonymous.saturating_sub(1),
        }
    }

    pub fn dismissed(&mut self, ids: &[String]) {
        if !ids.is_empty() {
            for i in ids {
                self.kept.remove(i);
            }
        } else if self.kept_anonymous > 0 {
            self.kept_anonymous -= 1;
        }
    }
}

/// A drawing id the client may name (draw.event ids).
pub fn valid_id(id: &str) -> bool {
    ID_RE.is_match(id)
}

pub const EVENT_KINDS: &[&str] = &["cleared", "dismissed", "moved", "paused", "resumed"];

pub fn feedback_line(kind: &str, ids: &[String], by: &str) -> String {
    let names = if ids.is_empty() {
        "a drawing".to_string()
    } else {
        ids.iter().map(|i| format!("@{i}")).collect::<Vec<_>>().join(", ")
    };
    match kind {
        "cleared" if by == "user" => "The user cleared your drawings. Do not draw them again unless asked.".into(),
        "cleared" => "Your drawings were cleared.".into(),
        "dismissed" if by == "client" => format!("The client removed {names}."),
        "dismissed" => format!("The user dismissed {names}. Do not draw it again unless asked."),
        "moved" => format!("{names} moved with its window or element: the screen changed, look again before clicking."),
        "paused" => "The user paused drawing: draw lines are not shown until they turn it back on. Answer with say.".into(),
        "resumed" => "Drawing is back on.".into(),
        other => format!("drawing event {other}"),
    }
}

#[cfg(test)]
mod tests {
    use crate::commands::{Parsed, parse_line};

    fn p(line: &str) -> Parsed {
        parse_line(line, Some(1000), Some(800), 0, None).expect(line)
    }

    #[test]
    fn shapes() {
        let Parsed::Command(c) = p("box 10 10 100 50 \"Here\" red keep @a") else { panic!() };
        assert_eq!(c.raw, "box 10 10 100 50 \"Here\" @a color=red keep");
        let Parsed::Rejected(r) = p("label 5 5 \"enter your password\"") else { panic!() };
        assert!(r.reason.contains("asks for a password"));
        assert!(parse_line("Label the field", Some(10), Some(10), 0, None).is_none());
        let Parsed::Command(c) = p("answer The menu is at the top") else { panic!() };
        assert_eq!(c.raw, "answer \"The menu is at the top\"");
        let Parsed::Command(c) = p("pen 10 10 5 5 5 5") else { panic!() };
        assert_eq!(c.raw, "pen 10 10 5 5 5 5");
    }
}
