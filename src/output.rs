// SPDX-License-Identifier: GPL-2.0-or-later
//! Where everything a command says goes.
//!
//! `--json`: one [`Message`] per line on stdout, flushed per line.
//! Human mode: the result on stdout, progress and diagnostics on stderr.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::CliError;
use crate::protocol::{
    ErrorMessage, Event, Log, LogLevel, Message, Progress, ProgressItem, ResultMessage,
    PROTOCOL_VERSION,
};

struct Sink {
    json: bool,
    quiet: bool,
    stderr_tty: bool,
    command: Mutex<Option<String>>,
    /// A `\r` progress line is on the terminal and must be cleared first.
    progress_open: AtomicBool,
    /// Serialises whole lines across threads (the tracing layer logs from any).
    lock: Mutex<()>,
    throttle: Mutex<Throttle>,
}

/// The shortest time between two identical progress lines.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// What a progress line says, to tell a repeat from news.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProgressKey {
    phase: String,
    current: u64,
    total: u64,
    index: Option<usize>,
    title: Option<String>,
}

/// Drops progress lines that repeat the last one written (same phase,
/// counts and item; rbl-export reports every 64 KiB checked and every MiB
/// copied) unless [`PROGRESS_INTERVAL`] has passed. Any line that says
/// something new — a new phase, another count, another track — and every
/// `current == total` line is written at once, so a dropped line never
/// hides a state: it is the same as the one before it.
#[derive(Debug, Default)]
struct Throttle {
    last: Option<(ProgressKey, Instant)>,
}

impl Throttle {
    fn admit(&mut self, key: ProgressKey, now: Instant) -> bool {
        let finished = key.total > 0 && key.current == key.total;
        if let Some((last, at)) = self.last.as_ref().filter(|_| !finished) {
            if *last == key && now.saturating_duration_since(*at) < PROGRESS_INTERVAL {
                return false;
            }
        }
        self.last = Some((key, now));
        true
    }
}

impl Sink {
    fn new(json: bool, quiet: bool, stderr_tty: bool) -> Self {
        Self {
            json,
            quiet,
            stderr_tty,
            command: Mutex::new(None),
            progress_open: AtomicBool::new(false),
            lock: Mutex::new(()),
            throttle: Mutex::new(Throttle::default()),
        }
    }
}

static SINK: OnceLock<Sink> = OnceLock::new();

fn sink() -> &'static Sink {
    SINK.get_or_init(|| Sink::new(false, false, false))
}

/// Configures output once, before anything is printed.
pub fn init(json: bool, quiet: bool) {
    let _ = SINK.set(Sink::new(json, quiet, std::io::stderr().is_terminal()));
}

#[must_use]
pub fn is_json() -> bool {
    sink().json
}

/// Names the running command (`usb.export`, …) for every later line.
pub fn set_command(name: &str) {
    if let Ok(mut command) = sink().command.lock() {
        *command = Some(name.to_owned());
    }
}

fn command() -> Option<String> {
    sink().command.lock().ok().and_then(|c| c.clone())
}

fn write_json(message: &Message) {
    let Ok(line) = serde_json::to_string(message) else {
        return;
    };
    let _guard = sink().lock.lock();
    let mut out = std::io::stdout().lock();
    // A closed stdout (caller went away) is not worth crashing over.
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn clear_progress_line(err: &mut impl Write) {
    if sink().progress_open.swap(false, Ordering::Relaxed) {
        let _ = write!(err, "\r\x1b[2K");
    }
}

/// Writes one human-mode diagnostic line to stderr.
pub fn human_line(text: &str) {
    let _guard = sink().lock.lock();
    let mut err = std::io::stderr().lock();
    clear_progress_line(&mut err);
    let _ = writeln!(err, "{text}");
}

pub fn progress(phase: &str, current: u64, total: u64, item: Option<ProgressItem>) {
    let s = sink();
    let key = ProgressKey {
        phase: phase.to_owned(),
        current,
        total,
        index: item.as_ref().and_then(|i| i.index),
        title: item.as_ref().map(|i| i.title.clone()),
    };
    let admitted = s
        .throttle
        .lock()
        .map_or(true, |mut t| t.admit(key, Instant::now()));
    if !admitted {
        return;
    }
    if s.json {
        write_json(&Message::Progress(Progress {
            protocol: PROTOCOL_VERSION,
            command: command().unwrap_or_default(),
            phase: phase.to_owned(),
            current,
            total,
            item,
        }));
        return;
    }
    if s.quiet {
        return;
    }
    let counter = if total > 0 {
        format!(" {current}/{total}")
    } else {
        String::new()
    };
    let title = item.map(|i| format!(" {}", i.title)).unwrap_or_default();
    let text = format!("[{phase}{counter}]{title}");
    let _guard = s.lock.lock();
    let mut err = std::io::stderr().lock();
    if s.stderr_tty {
        // One rewritten line, cut so it never wraps on a narrow terminal.
        let shown: String = text.chars().take(100).collect();
        let _ = write!(err, "\r\x1b[2K{shown}");
        let _ = err.flush();
        s.progress_open.store(true, Ordering::Relaxed);
    } else {
        let _ = writeln!(err, "{text}");
    }
}

/// A named event; `human` is what a person sees on stderr instead.
pub fn event(name: &str, data: serde_json::Value, human: &str) {
    if sink().json {
        write_json(&Message::Event(Event {
            protocol: PROTOCOL_VERSION,
            command: command().unwrap_or_default(),
            event: name.to_owned(),
            data,
        }));
    } else if !sink().quiet {
        human_line(human);
    }
}

/// A log line in JSON mode (called by the tracing layer).
pub fn log(level: LogLevel, message: String, target: Option<String>) {
    write_json(&Message::Log(Log {
        protocol: PROTOCOL_VERSION,
        level,
        message,
        target,
    }));
}

/// The terminal success line. `human` renders the result for a person.
pub fn result<T: Serialize>(data: &T, human: impl FnOnce() -> String) {
    if sink().json {
        let data = serde_json::to_value(data).unwrap_or(serde_json::Value::Null);
        write_json(&Message::Result(ResultMessage {
            protocol: PROTOCOL_VERSION,
            command: command().unwrap_or_default(),
            data,
        }));
    } else {
        {
            let _guard = sink().lock.lock();
            clear_progress_line(&mut std::io::stderr().lock());
        }
        let text = human();
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{}", text.trim_end());
        let _ = out.flush();
    }
}

/// The terminal failure line.
pub fn error(error: &CliError) {
    if sink().json {
        write_json(&Message::Error(ErrorMessage {
            protocol: PROTOCOL_VERSION,
            command: command(),
            code: error.code,
            message: error.message.clone(),
            exit_code: error.code.exit_code(),
            details: error.details.clone(),
        }));
    } else {
        human_line(&format!("error: {}", error.message));
        if let Some(details) = &error.details {
            if let Ok(pretty) = serde_json::to_string_pretty(details) {
                human_line(&pretty);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(phase: &str, current: u64, index: Option<usize>) -> ProgressKey {
        ProgressKey {
            phase: phase.into(),
            current,
            total: 10,
            index,
            title: index.map(|i| format!("t{i}")),
        }
    }

    #[test]
    fn repeats_are_throttled_news_is_not() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut t = Throttle::default();
        assert!(t.admit(key("check", 0, Some(0)), at(0)), "first line");
        assert!(!t.admit(key("check", 0, Some(0)), at(10)), "repeat");
        assert!(!t.admit(key("check", 0, Some(0)), at(99)), "repeat");
        assert!(
            t.admit(key("check", 0, Some(0)), at(100)),
            "interval passed"
        );
        assert!(t.admit(key("check", 1, Some(1)), at(101)), "next track");
        assert!(t.admit(key("copy", 1, Some(1)), at(102)), "phase change");
        assert!(
            t.admit(key("check", 1, Some(1)), at(103)),
            "phase change back"
        );
        assert!(t.admit(key("check", 10, None), at(104)), "done == total");
        assert!(
            t.admit(key("check", 10, None), at(105)),
            "done == total, always"
        );
    }
}
