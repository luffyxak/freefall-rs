//! The terminal look of `freefall` and `freefall setup`: a short falling-letters
//! intro, arrow-key pickers, a hidden key field, a smooth download bar and a
//! summary card. Everything falls back to plain lines when stdin or stdout is
//! not a terminal (pipes, scripts, CI), and colors follow `NO_COLOR`.
//! Set `FREEFALL_NO_ANIMATION=1` to skip the motion.

use std::io::Write;
#[cfg(not(unix))]
use std::io::Read;
use std::time::{Duration, Instant};

// ------------------------------------------------------------- terminal

pub fn interactive() -> bool {
    #[cfg(unix)]
    unsafe {
        libc::isatty(0) == 1 && libc::isatty(1) == 1 && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true)
    }
    #[cfg(not(unix))]
    false
}

/// Fancy output on stdout (colors and in-place redraws).
pub fn fancy_out() -> bool {
    #[cfg(unix)]
    unsafe {
        libc::isatty(1) == 1 && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true)
    }
    #[cfg(not(unix))]
    false
}

fn color_on() -> bool {
    std::env::var_os("NO_COLOR").is_none() && fancy_out()
}

fn motion_on() -> bool {
    std::env::var_os("FREEFALL_NO_ANIMATION").is_none() && fancy_out()
}

fn paint(code: &str, s: &str) -> String {
    if color_on() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}

pub fn accent(s: &str) -> String {
    paint("38;2;125;211;252", s)
}
pub fn strong(s: &str) -> String {
    paint("1", s)
}
pub fn dim(s: &str) -> String {
    paint("38;5;245", s)
}
pub fn good(s: &str) -> String {
    paint("38;2;52;211;153", s)
}
pub fn warn(s: &str) -> String {
    paint("38;2;251;191;36", s)
}

/// Sky blue to violet, one step per character.
fn gradient(s: &str) -> String {
    if !color_on() {
        return s.to_string();
    }
    let n = s.chars().count().max(2) - 1;
    let (a, b) = ((125.0, 211.0, 252.0), (167.0, 139.0, 250.0));
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        let t = i as f64 / n as f64;
        let mix = |x: f64, y: f64| (x + (y - x) * t) as u8;
        out += &format!("\x1b[1;38;2;{};{};{}m{c}", mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2));
    }
    out + "\x1b[0m"
}

fn flush() {
    let _ = std::io::stdout().flush();
}

fn width(s: &str) -> usize {
    // Visible width: skip ANSI escape sequences.
    let mut w = 0;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            if c.is_ascii_alphabetic() {
                esc = false;
            }
        } else if c == '\x1b' {
            esc = true;
        } else {
            w += 1;
        }
    }
    w
}

/// Raw keyboard input for pickers; restores the terminal (and the cursor)
/// when dropped, also on errors.
struct Raw {
    #[cfg(unix)]
    old: libc::termios,
}

impl Raw {
    fn new() -> Option<Raw> {
        #[cfg(unix)]
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return None;
            }
            let old = t;
            t.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSANOW, &t);
            print!("\x1b[?25l");
            flush();
            Some(Raw { old })
        }
        #[cfg(not(unix))]
        None
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.old);
        }
        print!("\x1b[?25h");
        flush();
    }
}

#[derive(PartialEq)]
enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Back,
    Cancel,
    Char(char),
    Other,
}

/// One byte straight from the terminal (not through std's buffer, so a
/// following poll sees the rest of an arrow key). `None` on timeout or EOF.
fn byte(timeout_ms: i32) -> Option<u8> {
    #[cfg(unix)]
    unsafe {
        if timeout_ms >= 0 {
            let mut fds = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
            if libc::poll(&mut fds, 1, timeout_ms) <= 0 {
                return None;
            }
        }
        let mut b = 0u8;
        (libc::read(0, (&mut b as *mut u8).cast(), 1) == 1).then_some(b)
    }
    #[cfg(not(unix))]
    {
        let _ = timeout_ms;
        let mut b = [0u8; 1];
        (std::io::stdin().read(&mut b).ok()? == 1).then_some(b[0])
    }
}

fn key() -> Key {
    let Some(b) = byte(-1) else { return Key::Cancel };
    match b {
        3 | 4 => Key::Cancel,
        b'\r' | b'\n' => Key::Enter,
        127 | 8 => Key::Back,
        27 => {
            // An arrow is ESC [ X (or ESC O X); a lone Esc cancels.
            let Some(a) = byte(40) else { return Key::Cancel };
            let Some(c) = byte(40) else { return Key::Other };
            match (a, c) {
                (b'[' | b'O', b'A') => Key::Up,
                (b'[' | b'O', b'B') => Key::Down,
                (b'[' | b'O', b'C') => Key::Right,
                (b'[' | b'O', b'D') => Key::Left,
                _ => Key::Other,
            }
        }
        c if c >= 0x20 => {
            // Collect a whole UTF-8 character.
            let need = match c {
                0xC0..=0xDF => 1,
                0xE0..=0xEF => 2,
                0xF0..=0xF7 => 3,
                _ => 0,
            };
            let mut buf = vec![c];
            for _ in 0..need {
                if let Some(x) = byte(40) {
                    buf.push(x);
                }
            }
            String::from_utf8(buf).ok().and_then(|s| s.chars().next()).map(Key::Char).unwrap_or(Key::Other)
        }
        _ => Key::Other,
    }
}

const STOPPED: &str = "setup stopped; nothing was changed";

// --------------------------------------------------------------- pieces

/// The intro: the letters of "freefall" fall into place.
pub fn intro(subtitle: &str) {
    let word: Vec<char> = "freefall".chars().collect();
    println!();
    if motion_on() {
        print!("\x1b[?25l");
        let rows = 3usize;
        let frames = word.len() + rows + 2;
        for f in 0..frames {
            if f > 0 {
                print!("\x1b[{rows}A");
            }
            for r in 0..rows {
                let mut line = String::from("  ");
                for (i, c) in word.iter().enumerate() {
                    let y = f.saturating_sub(i).min(rows - 1);
                    let started = f >= i;
                    if started && y == r {
                        line += &if r == rows - 1 { gradient(&c.to_string()) } else { dim(&c.to_string()) };
                    } else {
                        line.push(' ');
                    }
                    line.push(' ');
                }
                println!("\r\x1b[2K{line}");
            }
            flush();
            std::thread::sleep(Duration::from_millis(38));
        }
        // Settle into one line.
        print!("\x1b[{rows}A\x1b[J\x1b[?25h");
    }
    let spaced: String = word.iter().map(|c| format!("{c} ")).collect();
    println!("  {}", gradient(spaced.trim_end()));
    println!("  {}\n", dim(subtitle));
}

/// "Step 1 of 3  Model" and a one-line question under it.
pub fn step(n: usize, of: usize, title: &str, question: &str) {
    println!("  {} {}", dim(&format!("{n}/{of}")), strong(title));
    println!("  {}", dim(question));
}

/// The collapsed answer: "  ✔ Model    Gemini  gemini:...".
pub fn answered(label: &str, value: &str, note: &str) {
    let note = if note.is_empty() { String::new() } else { format!("  {}", dim(note)) };
    println!("  {} {:<11} {}{note}", good("✔"), label, accent(value));
}

pub fn info(text: &str) {
    println!("  {} {}", dim("·"), dim(text));
}

pub fn warning(text: &str) {
    println!("  {} {}", warn("!"), text);
}

/// Arrow-key list. Returns the picked index. Enter picks, 1-9 jump, Esc or
/// Ctrl+C stops (nothing is saved).
pub fn select(label: &str, options: &[(String, String)], default: usize) -> Result<usize, String> {
    let _raw = Raw::new().ok_or(STOPPED)?;
    let mut at = default.min(options.len().saturating_sub(1));
    let lw = options.iter().map(|o| o.0.chars().count()).max().unwrap_or(0);
    let draw = |at: usize, first: bool| {
        if !first {
            print!("\x1b[{}A", options.len() + 1);
        }
        for (i, (name, note)) in options.iter().enumerate() {
            let pad = " ".repeat(lw - name.chars().count());
            if i == at {
                println!("\r\x1b[2K  {} {}{pad}  {}", accent("›"), strong(&accent(name)), note);
            } else {
                println!("\r\x1b[2K    {}{pad}  {}", name, dim(note));
            }
        }
        println!("\r\x1b[2K  {}", dim("↑↓ to move · enter to pick · esc to quit"));
        flush();
    };
    draw(at, true);
    loop {
        match key() {
            Key::Up | Key::Char('k') => at = if at == 0 { options.len() - 1 } else { at - 1 },
            Key::Down | Key::Char('j') | Key::Char('\t') => at = (at + 1) % options.len(),
            Key::Char(c) if c.is_ascii_digit() => {
                let n = c.to_digit(10).unwrap() as usize;
                if (1..=options.len()).contains(&n) {
                    at = n - 1;
                }
            }
            Key::Enter => break,
            Key::Cancel => {
                print!("\x1b[{}A\x1b[J", options.len() + 1);
                return Err(STOPPED.into());
            }
            _ => continue,
        }
        draw(at, false);
    }
    // Collapse the list to the answer.
    print!("\x1b[{}A\x1b[J", options.len() + 1);
    flush();
    answered(label, &options[at].0, "");
    Ok(at)
}

/// A one-line text field with a default shown in grey.
pub fn input(label: &str, prompt: &str, default: &str, secret: bool) -> Result<String, String> {
    let _raw = Raw::new().ok_or(STOPPED)?;
    print!("\x1b[?25h");
    let mut text = String::new();
    let draw = |text: &str| {
        let shown = if secret { "•".repeat(text.chars().count().min(40)) } else { text.to_string() };
        let hint = if text.is_empty() && !default.is_empty() { dim(default) } else { String::new() };
        print!("\r\x1b[2K  {} {} {shown}{hint}", accent("›"), prompt);
        if text.is_empty() && !default.is_empty() {
            print!("\x1b[{}D", width(default));
        }
        flush();
    };
    draw(&text);
    loop {
        match key() {
            Key::Enter => break,
            Key::Back => {
                text.pop();
            }
            Key::Cancel => {
                println!();
                return Err(STOPPED.into());
            }
            Key::Char(c) => text.push(c),
            _ => {}
        }
        draw(&text);
    }
    let value = if text.trim().is_empty() { default.to_string() } else { text.trim().to_string() };
    print!("\r\x1b[2K");
    if secret {
        // The caller says where the key went.
    } else {
        answered(label, if value.is_empty() { "(none)" } else { &value }, "");
    }
    flush();
    Ok(value)
}

/// Yes / No toggle.
pub fn confirm(label: &str, question: &str, default: bool) -> Result<bool, String> {
    let _raw = Raw::new().ok_or(STOPPED)?;
    let mut yes = default;
    let draw = |yes: bool| {
        let (y, n) = if yes {
            (strong(&accent("● Yes")), dim("○ No"))
        } else {
            (dim("○ Yes"), strong(&accent("● No")))
        };
        print!("\r\x1b[2K  {} {question}   {y}  {n}", accent("›"));
        flush();
    };
    draw(yes);
    loop {
        match key() {
            Key::Left | Key::Right | Key::Up | Key::Down | Key::Char('\t') | Key::Char(' ') => yes = !yes,
            Key::Char('y') | Key::Char('Y') => {
                yes = true;
                break;
            }
            Key::Char('n') | Key::Char('N') => {
                yes = false;
                break;
            }
            Key::Enter => break,
            Key::Cancel => {
                println!();
                return Err(STOPPED.into());
            }
            _ => continue,
        }
        draw(yes);
    }
    print!("\r\x1b[2K");
    answered(label, if yes { "Yes" } else { "No" }, "");
    Ok(yes)
}

/// A smooth download bar: █ with eighth-blocks, percent, size, speed, time left.
pub struct Bar {
    title: String,
    total_mb: f64,
    start: Instant,
    last: Instant,
    done: bool,
}

impl Bar {
    pub fn new(title: &str, total_bytes: u64) -> Bar {
        let now = Instant::now();
        Bar { title: title.into(), total_mb: total_bytes as f64 / 1e6, start: now, last: now - Duration::from_secs(1), done: false }
    }

    pub fn set(&mut self, p: f64) {
        if self.done || (self.last.elapsed() < Duration::from_millis(50) && p < 1.0) {
            return;
        }
        self.last = Instant::now();
        let p = p.clamp(0.0, 1.0);
        let mb = p * self.total_mb;
        let secs = self.start.elapsed().as_secs_f64().max(0.001);
        let speed = mb / secs;
        let left = if speed > 0.05 && p < 1.0 { format!("  ~{:.0}s left", (self.total_mb - mb) / speed) } else { String::new() };
        if !fancy_out() {
            return; // the plain printer reports instead
        }
        const W: usize = 28;
        let eighths = (p * (W * 8) as f64).round() as usize;
        let full = eighths / 8;
        let part = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"][eighths % 8];
        let filled = format!("{}{part}", "█".repeat(full));
        let empty = "─".repeat(W - full - usize::from(!part.is_empty()));
        print!(
            "\r\x1b[2K  {} {}  {}{}  {:>3.0}%  {}",
            accent("↓"),
            self.title,
            gradient(&filled),
            dim(&empty),
            p * 100.0,
            dim(&format!("{mb:.0}/{:.0} MB  {speed:.1} MB/s{left}", self.total_mb)),
        );
        flush();
        if p >= 1.0 {
            self.done = true;
            print!("\r\x1b[2K");
            flush();
        }
    }
}

/// A spinner line on its own thread until `stop`.
pub struct Spinner {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Spinner {
    pub fn start(text: &str) -> Spinner {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = if motion_on() {
            let (s, text) = (stop.clone(), text.to_string());
            Some(std::thread::spawn(move || {
                let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let mut i = 0;
                print!("\x1b[?25l");
                while !s.load(std::sync::atomic::Ordering::Relaxed) {
                    print!("\r\x1b[2K  {} {}", accent(frames[i % frames.len()]), text);
                    flush();
                    i += 1;
                    std::thread::sleep(Duration::from_millis(70));
                }
                print!("\r\x1b[2K\x1b[?25h");
                flush();
            }))
        } else {
            None
        };
        Spinner { stop, handle }
    }

    pub fn stop(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// A rounded card: a title line and label/value rows.
pub fn card(title: &str, rows: &[(&str, String)], footer: &[String]) {
    let lw = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0);
    let mut lines: Vec<String> = vec![format!("{} {}", good("✔"), strong(title)), String::new()];
    for (l, v) in rows {
        lines.push(format!("{}{}  {}", dim(l), " ".repeat(lw - l.chars().count()), v));
    }
    if !footer.is_empty() {
        lines.push(String::new());
        lines.extend(footer.iter().cloned());
    }
    let inner = lines.iter().map(|l| width(l)).max().unwrap_or(0) + 4;
    let edge = "─".repeat(inner);
    println!("\n  {}", dim(&format!("╭{edge}╮")));
    for l in &lines {
        println!("  {}  {l}{}  {}", dim("│"), " ".repeat(inner - 4 - width(l)), dim("│"));
    }
    println!("  {}\n", dim(&format!("╰{edge}╯")));
}

/// A status row for the brain's start screen: "  ✔ Voice    whisper:base  on this Mac".
pub fn status(ok: bool, label: &str, value: &str, note: &str) {
    let mark = if ok { good("✔") } else { warn("●") };
    let note = if note.is_empty() { String::new() } else { format!("  {}", dim(note)) };
    println!("  {mark} {:<11} {value}{note}", label);
}

#[cfg(test)]
mod tests {
    #[test]
    fn width_skips_colors() {
        assert_eq!(super::width("\x1b[1;38;2;1;2;3mab\x1b[0mc"), 3);
        assert_eq!(super::width("✔ ok"), 4);
    }
}
