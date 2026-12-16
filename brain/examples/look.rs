//! Shows the terminal look without changing anything: the intro, a fake
//! download bar and a summary card. `cargo run --release --example look`
use freefall_brain::ui;

fn main() {
    ui::intro("setup · three questions, about a minute");
    ui::step(2, 3, "Voice", "Push to talk: how should your voice become text?");
    ui::answered("Voice", "Whisper base", "");
    ui::info("downloaded once; your voice never leaves this Mac");
    let mut bar = ui::Bar::new("whisper:base", 147_951_465);
    for i in 0..=120 {
        bar.set(i as f64 / 120.0);
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    ui::answered("Model file", "148 MB", "downloaded and checked");
    let s = ui::Spinner::start("loading the speech model");
    std::thread::sleep(std::time::Duration::from_millis(700));
    s.stop();
    ui::card(
        "Freefall is set up",
        &[("Model", ui::accent("gemini:gemini-3.1-flash-lite")), ("Voice", ui::accent("whisper:base"))],
        &[format!("Next: run {} and open the Freefall app.", ui::strong("freefall"))],
    );
}
