//! How the CLI looks: a few colors with fixed meanings, aligned rows, a small
//! waiting line and the prompt theme.
//!
//! Text is always painted here and printed with `anstream`, which removes the
//! colors when the output is not a terminal or `NO_COLOR` / `--no-color` is set.

use anstream::{eprint, println, AutoStream, ColorChoice};
use dialoguer::theme::{ColorfulTheme, SimpleTheme, Theme};
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const MUTED: &str = "90";

fn paint(code: &str, text: impl Display) -> String {
    format!("\x1b[{code}m{text}\x1b[0m")
}

/// Headings.
pub fn title(text: impl Display) -> String {
    paint("1", text)
}
/// Something worked or is on.
pub fn good(text: impl Display) -> String {
    paint("32", text)
}
/// Works, but needs a look.
pub fn warn(text: impl Display) -> String {
    paint("33", text)
}
/// Failed or blocked.
pub fn bad(text: impl Display) -> String {
    paint("31", text)
}
/// Labels and side notes.
pub fn muted(text: impl Display) -> String {
    paint(MUTED, text)
}
/// Commands to type and values that were changed.
pub fn accent(text: impl Display) -> String {
    paint("95", text)
}

/// A side note; `commands` in backticks stand out.
pub fn hint(text: &str) -> String {
    text.split('`')
        .enumerate()
        .filter(|(_, part)| !part.is_empty())
        .map(|(i, part)| if i % 2 == 1 { accent(part) } else { muted(part) })
        .collect()
}

pub fn on_off(on: bool) -> String {
    if on { good("on") } else { muted("off") }
}

pub fn yes_no(yes: bool) -> String {
    if yes { good("yes") } else { muted("no") }
}

/// `0` means "no limit" in every server setting that uses this.
pub fn or_no_limit(n: impl Into<u64>) -> String {
    match n.into() {
        0 => "no limit".into(),
        n => n.to_string(),
    }
}

/// `label  value` rows with the values in one column.
pub fn fields<L: AsRef<str>, V: Display>(rows: impl IntoIterator<Item = (L, V)>) {
    let rows: Vec<_> = rows.into_iter().collect();
    let width = rows.iter().map(|(l, _)| l.as_ref().chars().count()).max().unwrap_or_default();
    for (label, value) in rows {
        println!("  {}  {value}", muted(format!("{:<width$}", label.as_ref())));
    }
}

/// The entries of a JSON object as rows (`cache_entries` becomes `cache entries`).
pub fn json_rows(value: &serde_json::Value) -> Vec<(String, String)> {
    let show = |v: &serde_json::Value| match v {
        serde_json::Value::Null => "-".to_owned(),
        serde_json::Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    match value.as_object() {
        Some(map) => map.iter().map(|(k, v)| (k.replace('_', " "), show(v))).collect(),
        None => vec![("value".into(), show(value))],
    }
}

/// Shortens a side note so that its row fits next to `used` columns. Files and
/// pipes get the whole text.
pub fn fit(text: &str, used: usize) -> String {
    let term = dialoguer::console::Term::stdout();
    match term.size_checked() {
        Some((_, width)) if term.is_term() => {
            dialoguer::console::truncate_str(text, usize::from(width).saturating_sub(used + 1).max(10), "…").into_owned()
        }
        _ => text.to_owned(),
    }
}

/// Time and level of a log line in color; other lines stay as they are.
pub fn log_line(line: &str) -> String {
    let mut parts = line.trim_start().splitn(2, char::is_whitespace);
    let (Some(time), Some(rest)) = (parts.next(), parts.next()) else { return line.to_owned() };
    let rest = rest.trim_start();
    let (level, message) = rest.split_once(' ').unwrap_or((rest, ""));
    let level = match level {
        "ERROR" => bad("error"),
        "WARN" => warn("warn "),
        "INFO" => good("info "),
        "DEBUG" | "TRACE" => muted(level.to_lowercase()),
        _ => return line.to_owned(),
    };
    format!("{} {level} {message}", muted(time))
}

/// Whether stderr shows colors (prompts, the waiting line, live server logs).
pub fn stderr_color() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    *COLOR.get_or_init(|| AutoStream::choice(&std::io::stderr()) != ColorChoice::Never)
}

pub fn theme() -> &'static dyn Theme {
    static THEME: OnceLock<Box<dyn Theme + Send + Sync>> = OnceLock::new();
    let theme = THEME.get_or_init(|| if stderr_color() { Box::new(ColorfulTheme::default()) } else { Box::new(SimpleTheme) });
    theme.as_ref()
}

static BUSY: AtomicBool = AtomicBool::new(false);

/// Shows `label...` on a terminal until it is dropped. Quick work never shows
/// it, and only one is visible at a time.
#[must_use]
pub struct Busy(Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>);

pub fn busy(label: &'static str) -> Busy {
    use std::io::IsTerminal;
    if !std::io::stderr().is_terminal() || !stderr_color() || BUSY.swap(true, Ordering::SeqCst) {
        return Busy(None);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut frame = 0;
        loop {
            std::thread::park_timeout(Duration::from_millis(350));
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            eprint!("\r\x1b[2K{}", muted(format!("{label}{}", ".".repeat(frame % 3 + 1))));
            frame += 1;
        }
        if frame > 0 {
            eprint!("\r\x1b[2K");
        }
    });
    Busy(Some((stop, thread)))
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.0.take() {
            stop.store(true, Ordering::SeqCst);
            thread.thread().unpark();
            let _ = thread.join();
            BUSY.store(false, Ordering::SeqCst);
        }
    }
}
