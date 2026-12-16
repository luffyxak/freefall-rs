//! Accessibility element tables from the client (`ax.elements`), port of elements.py.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::Notify;

use crate::commands::{Elements, NORM1000, element_name, element_role, quote};
use crate::text::{is_cc, is_cc_or_cf};
use crate::util::{printable, py_round, split_ws, take};

pub const MAX_ELEMENTS: usize = 150;
pub const MAX_WIRE_ELEMENTS: usize = 300;
pub const MAX_TEXT: usize = 200;
pub const PROMPT_VALUE_CHARS: usize = 60;
pub const TEXT_KEYS: &[&str] = &["title", "label", "placeholder", "id", "value", "help", "ancestor", "dialog"];

fn clean_text(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    let s: String = if printable(s) {
        s.to_string()
    } else {
        s.chars()
            .filter_map(|c| {
                if printable(c.encode_utf8(&mut [0; 4])) {
                    Some(c)
                } else if is_cc_or_cf(c) && !is_cc(c) {
                    None
                } else {
                    Some(' ')
                }
            })
            .collect()
    };
    let out = take(&split_ws(&s).join(" "), MAX_TEXT).to_string();
    if out.is_empty() { None } else { Some(out) }
}

fn int32(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    if v.is_boolean() || !(v.is_i64() || v.is_u64()) {
        return None;
    }
    let n = v.as_i64()?;
    if (-(1i64 << 31)..(1i64 << 31)).contains(&n) { Some(n) } else { None }
}

#[derive(Debug, Clone)]
pub struct ElementTable {
    pub table: String,
    pub frame_seq: i64,
    pub width: i64,
    pub height: i64,
    /// In the client's order.
    pub elements: Vec<(i64, Value)>,
    pub truncated: bool,
}

impl ElementTable {
    pub fn fits(&self, w: i64, h: i64) -> bool {
        self.width == w && self.height == h
    }

    pub fn to_elements(&self) -> Elements {
        Elements { table: Some(self.table.clone()), map: self.elements.iter().cloned().collect() }
    }

    pub fn lines(&self, space: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (n, el) in self.elements.iter().take(MAX_ELEMENTS) {
            let g = |k: &str| el.get(k).and_then(Value::as_i64).unwrap_or(0);
            let (mut cx, mut cy) = (g("x") + g("w").div_euclid(2), g("y") + g("h").div_euclid(2));
            if space == NORM1000 {
                cx = py_round(cx as f64 * 1000.0 / self.width.max(1) as f64);
                cy = py_round(cy as f64 * 1000.0 / self.height.max(1) as f64);
            }
            let name = element_name(el);
            let mut line = format!("#{n} {}", element_role(el));
            if !name.is_empty() {
                line += &format!(" {}", quote(take(&name, PROMPT_VALUE_CHARS)));
            }
            if let Some(value) = el.get("value").and_then(Value::as_str) {
                if !value.is_empty() && value != name {
                    line += &format!(" = {}", quote(take(value, PROMPT_VALUE_CHARS)));
                }
            }
            if el.get("enabled") == Some(&Value::Bool(false)) {
                line += " (disabled)";
            }
            out.push(format!("{line} @{cx},{cy}"));
        }
        out
    }
}

pub fn parse_table(data: &Map<String, Value>) -> Result<ElementTable, String> {
    let table = data.get("table").and_then(Value::as_str).unwrap_or("");
    let tl = table.chars().count();
    if !(data.get("table").is_some_and(Value::is_string) && tl > 0 && tl <= 64 && printable(table)) {
        return Err("invalid element table id".into());
    }
    let seq = int32(data.get("frame_seq")).filter(|s| *s >= 0).ok_or("invalid element table frame_seq")?;
    let frame: Vec<i64> = match data.get("frame") {
        Some(Value::Array(a)) if a.len() == 2 => {
            a.iter().map(|v| int32(Some(v)).filter(|n| *n > 0)).collect::<Option<Vec<_>>>().unwrap_or_default()
        }
        _ => vec![],
    };
    if frame.len() != 2 {
        return Err("invalid element table frame size".into());
    }
    let els = match data.get("elements") {
        Some(Value::Array(a)) if a.len() <= MAX_WIRE_ELEMENTS => a,
        _ => return Err("invalid or oversized element list".into()),
    };
    let (w, h) = (frame[0], frame[1]);
    let mut out: Vec<(i64, Value)> = Vec::new();
    for e in els {
        let e = e.as_object().ok_or("invalid element")?;
        let n = int32(e.get("n"));
        let role = clean_text(e.get("role"));
        let bx: Vec<Option<i64>> = ["x", "y", "w", "h"].iter().map(|k| int32(e.get(*k))).collect();
        let (Some(n), Some(role)) = (n, role) else { return Err("invalid element".into()) };
        if n < 1 || bx.iter().any(Option::is_none) || out.iter().any(|(m, _)| *m == n) {
            return Err("invalid element".into());
        }
        let (x, y, ew, eh) = (bx[0].unwrap(), bx[1].unwrap(), bx[2].unwrap(), bx[3].unwrap());
        let (cx, cy) = (x + ew.div_euclid(2), y + eh.div_euclid(2));
        if ew <= 0 || eh <= 0 || !(0 <= cx && cx < w && 0 <= cy && cy < h) {
            continue;
        }
        let mut el = Map::new();
        el.insert("role".into(), Value::String(take(&role, 64).to_string()));
        for (k, v) in [("x", x), ("y", y), ("w", ew), ("h", eh)] {
            el.insert(k.into(), v.into());
        }
        for k in TEXT_KEYS {
            if let Some(v) = clean_text(e.get(*k)) {
                el.insert((*k).into(), Value::String(v));
            }
        }
        if e.get("enabled") == Some(&Value::Bool(false)) {
            el.insert("enabled".into(), Value::Bool(false));
        }
        out.push((n, Value::Object(el)));
        if out.len() >= MAX_ELEMENTS {
            break;
        }
    }
    let capped = out.len() >= MAX_ELEMENTS && els.len() > out.len();
    Ok(ElementTable {
        table: table.into(),
        frame_seq: seq,
        width: w,
        height: h,
        elements: out,
        truncated: data.get("truncated") == Some(&Value::Bool(true)) || capped,
    })
}

#[derive(Default)]
pub struct ElementStore {
    pub latest: RefCell<Option<Rc<RefCell<ElementTable>>>>,
    pub received: Cell<u64>,
    changed: Notify,
}

impl ElementStore {
    pub fn receive(&self, data: &Map<String, Value>) -> Result<(), String> {
        if data.get("unchanged") == Some(&Value::Bool(true)) {
            if let Some(t) = self.latest.borrow().as_ref() {
                let mut t = t.borrow_mut();
                let seq = int32(data.get("frame_seq"));
                let frame_ok = data.get("frame")
                    == Some(&Value::Array(vec![t.width.into(), t.height.into()]));
                if data.get("table").and_then(Value::as_str) == Some(t.table.as_str()) && seq.is_some() && frame_ok {
                    t.frame_seq = t.frame_seq.max(seq.unwrap());
                    self.received.set(self.received.get() + 1);
                    self.changed.notify_waiters();
                }
            }
            return Ok(());
        }
        let t = parse_table(data)?;
        *self.latest.borrow_mut() = Some(Rc::new(RefCell::new(t)));
        self.received.set(self.received.get() + 1);
        self.changed.notify_waiters();
        Ok(())
    }

    pub fn clear(&self) {
        *self.latest.borrow_mut() = None;
    }

    pub fn for_frame(&self, w: i64, h: i64) -> Option<ElementTable> {
        let t = self.latest.borrow();
        let t = t.as_ref()?.borrow();
        if t.fits(w, h) { Some(t.clone()) } else { None }
    }

    pub async fn wait_for(&self, seq: i64, w: i64, h: i64, timeout: f64) -> Option<ElementTable> {
        let end = tokio::time::Instant::now() + Duration::from_secs_f64(timeout);
        loop {
            let ok = self.latest.borrow().as_ref().is_some_and(|t| t.borrow().frame_seq >= seq);
            if ok || self.received.get() == 0 || tokio::time::Instant::now() >= end {
                break;
            }
            let n = self.changed.notified();
            if tokio::time::timeout_at(end, n).await.is_err() {
                break;
            }
        }
        self.for_frame(w, h)
    }
}
