// 0BSD — see LICENSE.
//! Minimal file/stderr logger. `off` by default; never writes to stdout.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

enum Sink {
    Off,
    Stderr,
    File(std::fs::File),
}

static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();

/// Initialize from `off | stderr | file:<path>`. Safe to call once; later calls are ignored.
pub fn init(spec: &str) {
    let sink = match spec.trim() {
        "" | "off" => Sink::Off,
        "stderr" => Sink::Stderr,
        other => match other.strip_prefix("file:") {
            Some(path) if !path.is_empty() => {
                match OpenOptions::new().create(true).append(true).open(path) {
                    Ok(file) => Sink::File(file),
                    Err(_) => Sink::Off,
                }
            }
            _ => Sink::Off,
        },
    };
    let _ = SINK.set(Mutex::new(sink));
}

/// `SKYDRIVE_LOG` overrides the config file value.
pub fn effective_spec(configured: &str) -> String {
    match std::env::var("SKYDRIVE_LOG") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => configured.to_string(),
    }
}

fn line(level: &str, message: &str) {
    let sink = SINK.get_or_init(|| Mutex::new(Sink::Off));
    let Ok(mut guard) = sink.lock() else { return };
    match &mut *guard {
        Sink::Off => {}
        Sink::Stderr => {
            let text = format!(
                "{} {:<5} {}\n",
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                level,
                message
            );
            let _ = std::io::stderr().write_all(text.as_bytes());
        }
        Sink::File(file) => {
            let text = format!(
                "{} {:<5} {}\n",
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                level,
                message
            );
            let _ = file.write_all(text.as_bytes());
        }
    }
}

pub fn info(message: impl AsRef<str>) {
    line("info", message.as_ref());
}

pub fn warn(message: impl AsRef<str>) {
    line("warn", message.as_ref());
}

pub fn error(message: impl AsRef<str>) {
    line("error", message.as_ref());
}
