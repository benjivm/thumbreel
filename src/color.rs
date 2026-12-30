//! Terminal color, on by default when stdout is a terminal.
//!
//! Off with `--no-color`, a non-empty `NO_COLOR`, `TERM=dumb`, or when stdout isn't a terminal (journald, pipes),
//! so logs and redirected output never carry escape codes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

static FORCED_OFF: AtomicBool = AtomicBool::new(false);

/// `--no-color`.
pub fn disable() {
    FORCED_OFF.store(true, Ordering::Relaxed);
}

fn enabled() -> bool {
    static AUTO: OnceLock<bool> = OnceLock::new();
    !FORCED_OFF.load(Ordering::Relaxed)
        && *AUTO.get_or_init(|| {
            use std::io::IsTerminal;
            std::io::stdout().is_terminal()
                && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
                && std::env::var_os("TERM").is_none_or(|t| t != "dumb")
        })
}

/// ANSI styling that is a no-op when color is off. Pad before painting so columns stay aligned.
#[derive(Clone, Copy)]
pub struct Paint(pub bool);

impl Paint {
    pub fn auto() -> Self {
        Paint(enabled())
    }
    pub fn on(self, code: &str, s: impl AsRef<str>) -> String {
        if self.0 {
            format!("\x1b[{code}m{}\x1b[0m", s.as_ref())
        } else {
            s.as_ref().to_string()
        }
    }
    pub fn dim(self, s: impl AsRef<str>) -> String {
        self.on("2", s)
    }
    pub fn bold(self, s: impl AsRef<str>) -> String {
        self.on("1", s)
    }
    pub fn red(self, s: impl AsRef<str>) -> String {
        self.on("31", s)
    }
    pub fn green(self, s: impl AsRef<str>) -> String {
        self.on("32", s)
    }
    pub fn yellow(self, s: impl AsRef<str>) -> String {
        self.on("33", s)
    }
    /// The whole-line conventions `say` applies: `warning:` yellow, `fatal:` red, `!!!` lines bold red.
    pub fn line(self, s: &str) -> String {
        if !self.0 {
            return s.to_string();
        }
        if s.starts_with("!!!") {
            return self.on("1;31", s);
        }
        for (prefix, code) in [("warning:", "33"), ("fatal:", "1;31")] {
            if let Some(rest) = s.strip_prefix(prefix) {
                return self.on(code, prefix) + rest;
            }
        }
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_is_plain_and_on_wraps() {
        assert_eq!(Paint(false).red("x"), "x");
        assert_eq!(Paint(false).line("warning: x"), "warning: x");
        assert_eq!(Paint(true).red("x"), "\x1b[31mx\x1b[0m");
        assert_eq!(Paint(true).line("warning: x"), "\x1b[33mwarning:\x1b[0m x");
        assert_eq!(Paint(true).line("!!! x"), "\x1b[1;31m!!! x\x1b[0m");
        assert_eq!(Paint(true).line("plain"), "plain");
    }
}
