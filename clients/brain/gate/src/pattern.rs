//! Python `re` patterns, read the way Python reads them, for fancy-regex.
//!
//! The deny patterns are kept exactly as `freefall/safety/gate.py`
//! compiles them (`pyclass.rs`, generated). The two engines differ in how
//! they read characters, so the patterns are translated before they compile:
//!
//! - `\w` and `\s` become Python's own classes (`pyclass::WORD`, `SPACE`):
//!   Rust's `\s` misses U+001C..U+001F, Rust's `\w` adds combining marks.
//!   They are never case-folded (`(?-i:...)`), as in Python.
//! - `\b` becomes look-around on Python's `\w`.
//! - Under IGNORECASE, Python's `i` also matches `İ` (U+0130) and `ı`
//!   (U+0131), and `[a-z]` matches them too; Rust's simple case folding
//!   does not. Both are spelled out. (`ſ` and the Kelvin sign fold the same
//!   way in both.)
//! - VERBOSE: whitespace and comments outside a class are dropped here.
//!
//! Anything else Python-only (backreferences, named groups, `\d`, `\A`, `\Z`)
//! is refused with a panic at first use, which every test hits: a new
//! construct in the Python patterns fails the build's tests, never silently.
//! `tests/parity.rs` compares every letter's case folding and the whole
//! patterns on every code point of the sweep with Python's verdicts.

use crate::pyclass::{SPACE, WORD};

/// Python's case-insensitive `i`: i, I, İ (U+0130), ı (U+0131).
const FOLD_I: &str = "(?-i:[iI\u{130}\u{131}])";
/// What Python's `[a-z]` adds under IGNORECASE beyond Rust's simple folding.
const FOLD_AZ_EXTRA: &str = "\u{130}\u{131}";

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub ignore_case: bool,
    pub multiline: bool,
    pub verbose: bool,
}

fn word() -> String {
    format!("(?-i:[{WORD}])")
}

fn space() -> String {
    format!("(?-i:[{SPACE}])")
}

fn boundary() -> String {
    let w = word();
    format!("(?:(?<={w})(?!{w})|(?<!{w})(?={w}))")
}

/// Python's VERBOSE whitespace (sre_parse WHITESPACE).
fn py_verbose_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// The pattern for fancy-regex, with the flags as an inline group.
pub fn translate(src: &str, flags: Flags) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut inline = String::new();
    if flags.ignore_case {
        inline.push('i');
    }
    if flags.multiline {
        inline.push('m');
    }
    if !inline.is_empty() {
        out.push_str(&format!("(?{inline})"));
    }
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if flags.verbose && py_verbose_space(c) {
            i += 1;
            continue;
        }
        if flags.verbose && c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        match c {
            '\\' => {
                let n = *chars.get(i + 1).expect("pattern ends in a backslash");
                match n {
                    'w' => out.push_str(&word()),
                    's' => out.push_str(&space()),
                    'b' => out.push_str(&boundary()),
                    'd' | 'D' | 'W' | 'S' | 'B' | 'A' | 'Z' | 'g' | 'N' => {
                        panic!("pattern.rs does not translate \\{n} yet")
                    }
                    d if d.is_ascii_digit() => panic!("backreference \\{d}: rewrite it without one"),
                    _ => {
                        out.push('\\');
                        out.push(n);
                    }
                }
                i += 2;
            }
            '[' => {
                let (class, next) = class(&chars, i, flags);
                out.push_str(&class);
                i = next;
            }
            '(' if chars.get(i + 1) == Some(&'?') => {
                out.push_str("(?");
                i += 2;
                match (chars.get(i), chars.get(i + 1)) {
                    (Some(':' | '!' | '='), _) => {
                        out.push(chars[i]);
                        i += 1;
                    }
                    (Some('<'), Some('!' | '=')) => {
                        out.push('<');
                        out.push(chars[i + 1]);
                        i += 2;
                    }
                    other => panic!("pattern.rs does not translate the group (?{other:?}"),
                }
            }
            'i' | 'I' if flags.ignore_case => {
                out.push_str(FOLD_I);
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// One `[...]` starting at `start`: the translated class and the index after it.
fn class(chars: &[char], start: usize, flags: Flags) -> (String, usize) {
    let mut j = start + 1;
    let mut body = String::new();
    let mut negated = false;
    let mut python_classes = false;
    if chars.get(j) == Some(&'^') {
        negated = true;
        j += 1;
    }
    if chars.get(j) == Some(&']') {
        body.push_str("\\]");
        j += 1;
    }
    while chars.get(j).is_some_and(|&c| c != ']') {
        let c = chars[j];
        if c == '\\' {
            let n = *chars.get(j + 1).expect("class ends in a backslash");
            match n {
                'w' => {
                    body.push_str(WORD);
                    python_classes = true;
                }
                's' => {
                    body.push_str(SPACE);
                    python_classes = true;
                }
                'd' | 'D' | 'W' | 'S' | 'b' => panic!("pattern.rs does not translate \\{n} in a class yet"),
                _ => {
                    body.push('\\');
                    body.push(n);
                }
            }
            j += 2;
            continue;
        }
        // Rust reads `[` as a nested class and `&&`, `~~` as set operations.
        if matches!(c, '[' | '&' | '~') {
            body.push('\\');
        }
        body.push(c);
        j += 1;
    }
    assert!(j < chars.len(), "unterminated class");
    // Decide on the Python source, not the translated body (\w's ranges hold
    // "a-z" too), and put the extra letters first: appended after a trailing
    // `-` (as in [\w./-]) they would turn it into a range.
    let src: String = chars[start..j].iter().collect();
    if flags.ignore_case && src.contains("a-z") {
        body.insert_str(0, FOLD_AZ_EXTRA);
    }
    let neg = if negated { "^" } else { "" };
    let class = format!("[{neg}{body}]");
    // A class with Python's \w or \s is not case-folded (Python does not
    // fold them); none of these classes holds a letter of its own.
    let class = if python_classes {
        assert!(
            !body.chars().any(|c| c.is_ascii_alphabetic() && !WORD.contains(c)),
            "letters next to \\w or \\s in a class"
        );
        format!("(?-i:{class})")
    } else {
        class
    };
    (class, j + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_escapes_and_flags() {
        let f = Flags {
            ignore_case: true,
            multiline: true,
            verbose: false,
        };
        let t = translate(r"(?:a|(?<!\|)b)\$", f);
        assert_eq!(t, r"(?im)(?:a|(?<!\|)b)\$");
        let t = translate("[^;&|]", f);
        assert_eq!(t, r"(?im)[^;\&|]");
        assert!(translate("if", f).contains(FOLD_I));
        assert!(translate("[a-z]", f).contains('\u{131}'));
        let v = Flags {
            verbose: true,
            ..Flags::default()
        };
        assert_eq!(translate("a b # c\n d", v), "abd");
    }

    #[test]
    #[should_panic(expected = "backreference")]
    fn backreferences_are_refused() {
        translate(r"(['])x\1", Flags::default());
    }
}
