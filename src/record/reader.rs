// 0BSD — see LICENSE.
//! §8.2 recording reader: tolerates in-progress and unclean recordings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::api::{ApiError, SessionFact};

#[derive(Debug, Clone)]
pub struct LoadedRecording {
    pub dir: PathBuf,
    pub events: Vec<SessionFact>,
    pub frames: BTreeMap<String, PathBuf>,
    pub meta: Value,
    pub unclean: bool,
    pub skipped_lines: usize,
}

/// Resolve a recording argument: a directory path, a recording id, or a unique id prefix.
pub fn resolve_recording(arg: &str, recordings_dir: &Path) -> Result<PathBuf, ApiError> {
    let direct = PathBuf::from(arg);
    if direct.join("events.jsonl").exists() {
        return Ok(direct);
    }
    let candidate = recordings_dir.join(arg);
    if candidate.join("events.jsonl").exists() {
        return Ok(candidate);
    }
    // Prefix match over recording directory names.
    let mut matches: Vec<PathBuf> = Vec::new();
    if let Ok(read) = std::fs::read_dir(recordings_dir) {
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("events.jsonl").exists() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == arg || name.starts_with(arg) || name.contains(arg) {
                    matches.push(path);
                }
            }
        }
    }
    match matches.len() {
        0 => Err(ApiError::bad_request(format!(
            "recording not found: {arg} (looked in {})",
            recordings_dir.display()
        ))),
        1 => Ok(matches.remove(0)),
        _ => Err(ApiError::bad_request(format!(
            "recording id prefix '{arg}' is ambiguous ({} matches)",
            matches.len()
        ))),
    }
}

/// Load `events.jsonl`, `meta.json` and the frame paths of a recording directory.
pub fn load(dir: &Path) -> Result<LoadedRecording, ApiError> {
    let events_path = dir.join("events.jsonl");
    let raw = std::fs::read_to_string(&events_path).map_err(|e| {
        ApiError::bad_request(format!("cannot read {}: {e}", events_path.display()))
    })?;

    let mut events = Vec::new();
    let mut skipped_lines = 0usize;
    let lines: Vec<&str> = raw.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SessionFact>(line) {
            Ok(fact) => events.push(fact),
            Err(_) => {
                // An in-progress or SIGKILLed recording can end with a torn line.
                let is_last = index + 1 == lines.len();
                if is_last {
                    skipped_lines += 1;
                } else {
                    skipped_lines += 1;
                }
            }
        }
    }

    let meta = match std::fs::read_to_string(dir.join("meta.json")) {
        Ok(text) => serde_json::from_str::<Value>(&text).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    let unclean = meta
        .get("unclean")
        .and_then(Value::as_bool)
        .unwrap_or(meta.is_null());

    let mut frames = BTreeMap::new();
    if let Ok(read) = std::fs::read_dir(dir.join("frames")) {
        for entry in read.flatten() {
            let path = entry.path();
            if let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().to_string()) {
                frames.insert(stem, path);
            }
        }
    }

    Ok(LoadedRecording {
        dir: dir.to_path_buf(),
        events,
        frames,
        meta,
        unclean,
        skipped_lines,
    })
}
