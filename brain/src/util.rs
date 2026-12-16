//! Small helpers that give Rust strings Python's semantics where the port
//! depends on them (strip, split, isprintable).

pub fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

pub fn strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

pub fn split_ws(s: &str) -> Vec<&str> {
    s.split(py_space).filter(|t| !t.is_empty()).collect()
}

/// `" ".join(s.split())`
pub fn squash(s: &str) -> String {
    split_ws(s).join(" ")
}

fn format_char(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{890}'..='\u{891}' | '\u{8e2}'
        | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0001}' | '\u{e0020}'..='\u{e007f}')
}

/// Python's str.isprintable(): no control, format, separator (but space),
/// private-use or surrogate characters.
pub fn printable(s: &str) -> bool {
    s.chars().all(|c| {
        c == ' '
            || !(c.is_control()
                || py_space(c)
                || format_char(c)
                || ('\u{e000}'..='\u{f8ff}').contains(&c)
                || c >= '\u{f0000}')
    })
}

pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// The first `n` characters.
pub fn take(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Python repr() of a str, enough for messages (`'x'`).
pub fn repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// Lowercase hex of random bytes (uuid4().hex stand-in).
pub fn hex_id(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("random");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Python round(): half to even.
pub fn py_round(v: f64) -> i64 {
    let r = v.round();
    if (v - v.trunc()).abs() == 0.5 {
        let t = v.trunc();
        if (t as i64) % 2 == 0 { t as i64 } else { r as i64 }
    } else {
        r as i64
    }
}

/// "~/x" -> "$HOME/x".
pub fn expand_home(p: &str) -> String {
    match p.strip_prefix("~/").or(if p == "~" { Some("") } else { None }) {
        Some(rest) => {
            let home = std::env::var("HOME").unwrap_or_default();
            if rest.is_empty() { home } else { format!("{home}/{rest}") }
        }
        None => p.to_string(),
    }
}
