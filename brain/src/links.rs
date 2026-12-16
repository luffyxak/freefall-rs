//! URL rules for `open` (port of `freefall/open_links.py`). No DNS, network
//! calls or application lookup.

use std::sync::LazyLock;

use regex::Regex;

static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*:").unwrap());
static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$").unwrap()
});
static BAD_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[\s\\"<>]|%(?:$|[^0-9a-fA-F]|.[^0-9a-fA-F]|.$)"#).unwrap());
static MAILTO_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^@/:,;?&%]+@[\w.-]+$").unwrap());

pub const REFUSED: &str = "open_scheme_refused: use an HTTP or HTTPS link or a mailto draft";
pub const INVALID: &str = "open_invalid_url: check the address and encode spaces as %20";

pub fn has_scheme(name: &str) -> bool {
    SCHEME.is_match(name)
}

/// Recognize explicit schemes even when invalid, so the planner never retries them.
pub fn instant_link(name: &str) -> Option<String> {
    let host = name.split(['/', '#', '?']).next().unwrap_or("");
    let (domain, port) = host.split_once(':').unwrap_or((host, ""));
    let d = domain.to_lowercase();
    let mut local = ["com.", "org.", "net.", "io."].iter().any(|p| d.starts_with(p)) && domain.matches('.').count() >= 2;
    local |= [".app", ".exe", ".txt", ".md", ".pdf", ".docx", ".xlsx"].iter().any(|s| d.ends_with(s));
    if !local && DOMAIN.is_match(domain) && (port.is_empty() || port.chars().all(|c| c.is_ascii_digit())) {
        return Some(format!("https://{name}"));
    }
    if SCHEME.is_match(name) {
        return Some(name.to_string());
    }
    None
}

fn printable(s: &str) -> bool {
    s.chars().all(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{200b}'..='\u{200f}' | '\u{feff}' | '\u{ad}') && (c == ' ' || !c.is_whitespace()))
}

/// Plain app and folder names are resolved by the client as before.
pub fn link_error(name: &str) -> Option<&'static str> {
    let name = crate::keys::py_strip(name);
    if !SCHEME.is_match(name) {
        return None;
    }
    let scheme = name.split(':').next().unwrap_or("").to_lowercase();
    if !["http", "https", "mailto"].contains(&scheme.as_str()) {
        return Some(REFUSED);
    }
    let decoded = percent_encoding::percent_decode_str(name).decode_utf8_lossy();
    if BAD_CHARS.is_match(name) || !printable(&decoded) {
        return Some(INVALID);
    }
    if scheme == "mailto" {
        let rest = &name[7..];
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        if rest.starts_with("//") || name.contains('#') || !MAILTO_PATH.is_match(path) {
            return Some(INVALID);
        }
        if !query.is_empty()
            && query.split('&').any(|f| {
                let key = f.split('=').next().unwrap_or("").to_lowercase();
                !(key == "subject" || key == "body") || !f.contains('=')
            })
        {
            return Some(INVALID);
        }
        return None;
    }
    match url::Url::parse(name) {
        Ok(u) => {
            let after = &name[scheme.len() + 1..];
            let netloc = after.strip_prefix("//").unwrap_or("").split(['/', '?', '#']).next().unwrap_or("");
            if u.host_str().is_none_or(str::is_empty)
                || netloc.is_empty()
                || netloc.contains('@')
                || netloc.contains('%')
                || u.port() == Some(0)
                || netloc.ends_with(':')
            {
                return Some(INVALID);
            }
            None
        }
        Err(_) => Some(INVALID),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links() {
        assert_eq!(instant_link("example.com").unwrap(), "https://example.com");
        assert!(instant_link("Notes.app").is_none());
        assert!(instant_link("Safari").is_none());
        assert_eq!(link_error("file:///etc"), Some(REFUSED));
        assert_eq!(link_error("https://a b.com"), Some(INVALID));
        assert_eq!(link_error("https://example.com/x"), None);
        assert_eq!(link_error("mailto:a@b.com?subject=hi"), None);
        assert_eq!(link_error("mailto:a@b.com?cc=x"), Some(INVALID));
        assert_eq!(link_error("https://u@example.com"), Some(INVALID));
        assert_eq!(link_error("https://example.com/%zz"), Some(INVALID));
    }
}
