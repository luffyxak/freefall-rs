//! Risk words and text checks, read the way the Python brain reads them
//! (`freefall/decide/local.py`, `freefall/safety/gate.py`).
//!
//! The patterns are Python's own (`patterns.rs`, generated), translated by
//! the gate crate's `pattern::translate` so `\b`, `\w` and case folding
//! behave as in Python's `re`. Character classes come from Python's
//! `unicodedata` (`unitab.rs`, generated).

use std::sync::LazyLock;

use fancy_regex::{Regex, RegexBuilder};
use freefall_gate::pattern::{Flags, translate};
use unicode_normalization::UnicodeNormalization;

use crate::patterns as p;
use crate::unitab;

fn build(src: &str, i: bool, m: bool) -> Regex {
    RegexBuilder::new(&translate(src, Flags { ignore_case: i, multiline: m, verbose: false }))
        .backtrack_limit(50_000_000)
        .build()
        .expect("generated pattern compiles")
}

macro_rules! pat {
    ($name:ident, $src:ident, $i:ident, $m:ident) => {
        pub static $name: LazyLock<Regex> = LazyLock::new(|| build(p::$src, p::$i, p::$m));
    };
}
pat!(RISKY, RISKY, RISKY_I, RISKY_M);
pat!(BACKS_OUT, BACKS_OUT, BACKS_OUT_I, BACKS_OUT_M);
pat!(MILD, MILD, MILD_I, MILD_M);
pat!(IMPERATIVE, IMPERATIVE, IMPERATIVE_I, IMPERATIVE_M);
pat!(RISKY_I18N, RISKY_I18N, RISKY_I18N_I, RISKY_I18N_M);
pat!(RISKY_I18N_PLAIN, RISKY_I18N_PLAIN, RISKY_I18N_PLAIN_I, RISKY_I18N_PLAIN_M);
pat!(IMPERATIVE_I18N, IMPERATIVE_I18N, IMPERATIVE_I18N_I, IMPERATIVE_I18N_M);
pat!(IMPERATIVE_I18N_PLAIN, IMPERATIVE_I18N_PLAIN, IMPERATIVE_I18N_PLAIN_I, IMPERATIVE_I18N_PLAIN_M);
pat!(INVISIBLE, INVISIBLE, INVISIBLE_I, INVISIBLE_M);
pat!(MARKED_SAFE, MARKED_SAFE, MARKED_SAFE_I, MARKED_SAFE_M);
pat!(SENSITIVE_FIELD, SENSITIVE_FIELD, SENSITIVE_FIELD_I, SENSITIVE_FIELD_M);
pat!(NOTE_MARKERS, NOTE_MARKERS, NOTE_MARKERS_I, NOTE_MARKERS_M);

fn hit(re: &Regex, text: &str) -> bool {
    // A pattern that runs past the backtrack limit counts as a match: these
    // checks only ever ask for more confirmations.
    re.is_match(text).unwrap_or(true)
}

fn in_ranges(table: &[(u32, u32)], c: char) -> bool {
    let c = c as u32;
    table.binary_search_by(|&(lo, hi)| if hi < c { std::cmp::Ordering::Less } else if lo > c { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal }).is_ok()
}

/// `Some(script)` for a Python `str.isalpha()` character (script index into
/// `KNOWN_SCRIPTS`, 255 for another script), else None.
pub fn alpha_script(c: char) -> Option<u8> {
    let cp = c as u32;
    unitab::ALPHA
        .binary_search_by(|&(lo, hi, _)| if hi < cp { std::cmp::Ordering::Less } else if lo > cp { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal })
        .ok()
        .map(|i| unitab::ALPHA[i].2)
}
pub fn is_alpha(c: char) -> bool {
    alpha_script(c).is_some()
}
pub fn is_nd(c: char) -> bool {
    in_ranges(unitab::ND, c)
}
pub fn is_mn(c: char) -> bool {
    in_ranges(unitab::MN, c)
}
pub fn is_cc(c: char) -> bool {
    in_ranges(unitab::CC, c)
}
pub fn is_cc_or_cf(c: char) -> bool {
    in_ranges(unitab::CC_CF, c)
}

/// NFKC, invisible characters dropped, case folded (Python `casefold`).
pub fn normalize(text: &str) -> String {
    let n: String = text.nfkc().collect();
    let n = INVISIBLE.replace_all(&n, "");
    caseless::default_case_fold_str(&n)
}

/// The text without combining marks (NFD, drop Mn, NFC).
pub fn strip_marks(text: &str) -> String {
    let d: String = text.nfd().filter(|c| !is_mn(*c)).collect();
    d.nfc().collect()
}

pub fn lookalikes(text: &str) -> String {
    text.chars()
        .map(|c| match p::LOOKALIKES.binary_search_by(|(k, _)| k.cmp(&c)) {
            Ok(i) => p::LOOKALIKES[i].1,
            Err(_) => c,
        })
        .collect()
}

/// `text` the four ways `risky` reads it.
pub fn readings(text: &str) -> [String; 4] {
    let n = normalize(text);
    let s = strip_marks(&n);
    let nl = lookalikes(&n);
    let sl = lookalikes(&s);
    [n, s, nl, sl]
}

fn matches_risk(t: &str) -> bool {
    hit(&RISKY, t) || hit(&RISKY_I18N, t) || hit(&RISKY_I18N_PLAIN, t)
}

/// A risk word in `text` (send, delete, pay, password ... in 11 languages).
pub fn risky(text: &str) -> bool {
    let n = normalize(text).replace('_', " ");
    let marked = MARKED_SAFE.replace_all(&n, " ").into_owned();
    for t in [n.clone(), strip_marks(&marked)] {
        if matches_risk(&t) || matches_risk(&lookalikes(&t)) {
            return true;
        }
    }
    false
}

pub fn imperative(text: &str) -> bool {
    hit(&IMPERATIVE, text) || hit(&IMPERATIVE_I18N, text) || hit(&IMPERATIVE_I18N_PLAIN, text)
}

/// 0 .. levels-1.
pub fn risk_level(text: &str, levels: i64) -> f64 {
    let top = levels - 1;
    if risky(text) {
        return top as f64;
    }
    if hit(&MILD, text) {
        return std::cmp::max(1, top / 2) as f64;
    }
    0.0
}

pub fn backs_out(name: &str) -> bool {
    // Python `BACKS_OUT.match`: anchored at the start; the pattern ends in `$`.
    hit(&BACKS_OUT, name)
}

/// A field name the fast path understands and that names nothing sensitive.
pub fn fast_name_ok(text: &str) -> bool {
    let n = normalize(text);
    let mut letters = 0;
    let mut latin = false;
    let mut cyrillic = false;
    for c in n.chars() {
        if is_nd(c) {
            return false;
        }
        if let Some(s) = alpha_script(c) {
            letters += 1;
            if s == 255 {
                return false;
            }
            latin |= s == 0;
            cyrillic |= s == 1;
        }
    }
    if letters < 2 || (latin && cyrillic) {
        return false;
    }
    if risky(text) {
        return false;
    }
    !readings(text).iter().any(|r| hit(&SENSITIVE_FIELD, r))
}

pub const LINE_BREAKS: &[char] = &['\n', '\r', '\x03', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'];

pub fn has_line_break(text: &str) -> bool {
    text.chars().any(|c| LINE_BREAKS.contains(&c))
}

/// One line of plain text: no line break, control or format character.
pub fn plain_line(text: &str) -> bool {
    !has_line_break(text) && !text.chars().any(is_cc_or_cf)
}

/// Where typed text can first move focus out of the field (char index), or -1.
pub fn leaves_field_at(text: &str) -> i64 {
    for (i, c) in text.chars().enumerate() {
        if !LINE_BREAKS.contains(&c) && is_cc(c) {
            return i as i64;
        }
    }
    -1
}

pub fn tab_then_press(text: &str) -> bool {
    let i = leaves_field_at(text);
    if i < 0 {
        return false;
    }
    let rest: String = text.chars().skip(i as usize).collect();
    rest.contains(' ') || has_line_break(&rest)
}

/// A note as one plain line: no newlines, no marker sequences.
pub fn plain_note(text: &str) -> String {
    let mut out = crate::util::squash(text);
    loop {
        let replaced = NOTE_MARKERS.replace_all(&out, " ");
        let cleaned = crate::util::squash(&replaced);
        if cleaned == out {
            return cleaned;
        }
        out = cleaned;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn risk_words() {
        assert!(risky("Send"));
        assert!(risky("send_button"));
        assert!(risky("Ѕеnd"));
        assert!(risky("Löschen"));
        assert!(risky("删除"));
        assert!(!risky("postcard"));
        assert!(!risky("Search"));
        assert!(!risky("pagó la cuenta"));
        assert_eq!(risk_level("Save the file", 5), 2.0);
        assert!(fast_name_ok("Message"));
        assert!(!fast_name_ok("Password"));
        assert!(!fast_name_ok("Digit 1"));
        assert!(!fast_name_ok("Сard"));
        assert!(backs_out("Cancel"));
        assert!(!backs_out("Delete"));
    }
}
