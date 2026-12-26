// 0BSD — see LICENSE.
//! §8.1 background recording writer: bounded queue, never blocks an action.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{ApiError, SessionFact, now_rfc3339};
use crate::config::RecordConfig;

const QUEUE_CAPACITY: usize = 256;

#[derive(Debug, Default)]
struct Stats {
    events: AtomicU64,
    frames: AtomicU64,
    dropped: AtomicU64,
    bytes: AtomicU64,
    recording_seq: AtomicU64,
    fatal: std::sync::Mutex<Option<String>>,
}

impl Stats {
    fn set_fatal(&self, reason: impl Into<String>) {
        let mut guard = self.fatal.lock().unwrap();
        if guard.is_none() {
            *guard = Some(reason.into());
        }
    }
    fn fatal(&self) -> Option<String> {
        self.fatal.lock().unwrap().clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecordingMeta {
    pub version: u32,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub monitors: Vec<Value>,
    pub capabilities: Option<Value>,
    pub skydrive_version: String,
    #[serde(default)]
    pub dropped: u64,
    #[serde(default)]
    pub unclean: bool,
    #[serde(default)]
    pub include_text: bool,
    #[serde(default)]
    pub frames: bool,
}

enum Msg {
    Fact(SessionFact),
    Frame {
        observation_id: String,
        bytes: Vec<u8>,
        ext: String,
    },
    Stop {
        meta: RecordingMeta,
        ack: SyncSender<Result<RecordSummary, String>>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordSummary {
    pub id: String,
    pub dir: String,
    pub bytes: u64,
    pub events: u64,
    pub frames: u64,
    pub dropped: u64,
}

struct Active {
    id: String,
    dir: PathBuf,
    started_at: String,
    tx: SyncSender<Msg>,
    stats: Arc<Stats>,
    worker: Option<JoinHandle<()>>,
}

pub struct Recorder {
    cfg: RecordConfig,
    active: Option<Active>,
}

pub struct Started {
    pub id: String,
    pub dir: PathBuf,
}

fn make_id() -> String {
    let now = chrono::Utc::now();
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{stamp}-{:04x}",
        (nanos ^ (std::process::id() << 8)) & 0xffff
    )
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(md) = entry.metadata() {
                total += md.len();
            }
        }
    }
    total
}

/// Prune the oldest recordings until the total stays under `max_bytes`.
pub fn prune_oldest(dir: &Path, max_bytes: u64) {
    let Ok(read) = fs::read_dir(dir) else { return };
    let mut entries: Vec<(std::time::SystemTime, PathBuf, u64)> = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        entries.push((modified, path.clone(), dir_size(&path)));
    }
    entries.sort_by_key(|(t, _, _)| *t);
    let mut total: u64 = entries.iter().map(|(_, _, s)| *s).sum();
    for (_, path, size) in entries {
        if total <= max_bytes {
            break;
        }
        if fs::remove_dir_all(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

impl Recorder {
    pub fn new(cfg: RecordConfig) -> Self {
        Self { cfg, active: None }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn config(&self) -> &RecordConfig {
        &self.cfg
    }

    pub fn active_dir(&self) -> Option<&Path> {
        self.active.as_ref().map(|a| a.dir.as_path())
    }

    pub fn start(&mut self) -> Result<Started, ApiError> {
        if let Some(active) = &self.active {
            return Ok(Started {
                id: active.id.clone(),
                dir: active.dir.clone(),
            });
        }
        let root = self.cfg.recordings_dir();
        fs::create_dir_all(&root)
            .map_err(|e| ApiError::bad_request(format!("cannot create recordings dir: {e}")))?;
        prune_oldest(&root, self.cfg.max_bytes.saturating_sub(1));
        let id = make_id();
        let dir = root.join(&id);
        fs::create_dir_all(dir.join("frames"))
            .map_err(|e| ApiError::bad_request(format!("cannot create recording dir: {e}")))?;

        let (tx, rx) = sync_channel::<Msg>(QUEUE_CAPACITY);
        let stats = Arc::new(Stats::default());
        let dir_clone = dir.clone();
        let frames = self.cfg.frames;
        let stats_clone = stats.clone();
        let worker = std::thread::Builder::new()
            .name("skydrive-recorder".into())
            .spawn(move || writer_loop(&dir_clone, frames, rx, stats_clone))
            .map_err(|e| ApiError::bad_request(format!("cannot spawn recorder: {e}")))?;

        self.active = Some(Active {
            id: id.clone(),
            dir: dir.clone(),
            started_at: now_rfc3339(),
            tx,
            stats,
            worker: Some(worker),
        });
        Ok(Started { id, dir })
    }

    /// Append a fact to the recording (non-blocking; dropped when the queue is full).
    pub fn record_fact(&mut self, fact: &SessionFact) {
        let Some(active) = &self.active else { return };
        let mut recorded = fact.clone();
        recorded.recording_seq =
            Some(active.stats.recording_seq.fetch_add(1, Ordering::SeqCst) + 1);
        match active.tx.try_send(Msg::Fact(recorded)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                active.stats.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// Queue a frame PNG for the recording (non-blocking; dropped when disabled/full).
    pub fn record_frame(&mut self, observation_id: &str, bytes: &[u8], ext: &str) {
        let Some(active) = &self.active else { return };
        if !self.cfg.frames {
            return;
        }
        let msg = Msg::Frame {
            observation_id: observation_id.to_string(),
            bytes: bytes.to_vec(),
            ext: ext.to_string(),
        };
        match active.tx.try_send(msg) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                active.stats.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// A disk-full/unwritable failure reported by the writer thread.
    pub fn fatal_error(&self) -> Option<String> {
        self.active.as_ref().and_then(|a| a.stats.fatal())
    }

    /// Close the active recording (if any) after a fatal write error. Returns the reason.
    pub fn stop_after_fatal(&mut self) -> Option<String> {
        let reason = self.fatal_error()?;
        let meta = RecordingMeta {
            version: 1,
            started_at: self
                .active
                .as_ref()
                .map(|a| a.started_at.clone())
                .unwrap_or_default(),
            ended_at: None,
            monitors: Vec::new(),
            capabilities: None,
            skydrive_version: crate::api::VERSION.to_string(),
            ..RecordingMeta::default()
        };
        let _ = self.stop(meta);
        Some(reason)
    }

    pub fn status_json(&self) -> Value {
        match &self.active {
            Some(active) => {
                let (events, frames, dropped, bytes) = snapshot(&active.stats);
                serde_json::json!({
                    "ok": true,
                    "active": true,
                    "id": active.id,
                    "dir": active.dir.display().to_string(),
                    "bytes": bytes,
                    "events": events,
                    "frames": frames,
                    "dropped": dropped,
                })
            }
            None => serde_json::json!({
                "ok": true, "active": false, "dir": serde_json::Value::Null,
                "bytes": 0, "events": 0, "frames": 0, "dropped": 0,
            }),
        }
    }

    pub fn stop(&mut self, meta_extra: RecordingMeta) -> Result<RecordSummary, ApiError> {
        let Some(mut active) = self.active.take() else {
            return Err(ApiError::bad_request("no active recording"));
        };
        let (ack_tx, ack_rx) = sync_channel(1);
        let mut meta = meta_extra;
        meta.started_at = active.started_at.clone();
        meta.dropped = active.stats.dropped.load(Ordering::SeqCst);
        meta.include_text = self.cfg.include_text;
        meta.frames = self.cfg.frames;
        meta.ended_at = Some(now_rfc3339());
        meta.unclean = false;
        // The stop message must get through even if the queue is busy: spin briefly.
        let mut pending = Some(Msg::Stop { meta, ack: ack_tx });
        for _ in 0..200 {
            let msg = match pending.take() {
                Some(m) => m,
                None => break,
            };
            match active.tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Full(m)) => {
                    pending = Some(m);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err(ApiError::bad_request("recorder worker died"));
                }
            }
        }
        if let Some(handle) = active.worker.take() {
            let _ = handle.join();
        }
        let summary = match ack_rx.try_recv() {
            Ok(Ok(summary)) => summary,
            Ok(Err(e)) => return Err(ApiError::bad_request(e)),
            Err(_) => RecordSummary {
                id: active.id.clone(),
                dir: active.dir.display().to_string(),
                bytes: dir_size(&active.dir),
                events: active.stats.events.load(Ordering::SeqCst),
                frames: active.stats.frames.load(Ordering::SeqCst),
                dropped: active.stats.dropped.load(Ordering::SeqCst),
            },
        };
        // Keep the recordings ring bounded after every closed recording.
        prune_oldest(&self.cfg.recordings_dir(), self.cfg.max_bytes);
        Ok(summary)
    }
}

fn snapshot(stats: &Stats) -> (u64, u64, u64, u64) {
    (
        stats.events.load(Ordering::SeqCst),
        stats.frames.load(Ordering::SeqCst),
        stats.dropped.load(Ordering::SeqCst),
        stats.bytes.load(Ordering::SeqCst),
    )
}

fn writer_loop(
    dir: &Path,
    frames_enabled: bool,
    rx: std::sync::mpsc::Receiver<Msg>,
    stats: Arc<Stats>,
) {
    let events_path = dir.join("events.jsonl");
    let mut events_file = match File::create(&events_path) {
        Ok(f) => Some(BufWriter::new(f)),
        Err(e) => {
            stats.set_fatal(format!("cannot create events.jsonl: {e}"));
            None
        }
    };
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Fact(fact) => {
                if let Some(file) = events_file.as_mut() {
                    if let Ok(mut line) = serde_json::to_string(&fact) {
                        line.push('\n');
                        if let Err(e) = file.write_all(line.as_bytes()).and_then(|_| file.flush()) {
                            stats.dropped.fetch_add(1, Ordering::SeqCst);
                            stats.set_fatal(format!("events.jsonl write failed: {e}"));
                        } else {
                            stats.events.fetch_add(1, Ordering::SeqCst);
                            stats.bytes.fetch_add(line.len() as u64, Ordering::SeqCst);
                        }
                    }
                }
            }
            Msg::Frame {
                observation_id,
                bytes,
                ext,
            } => {
                if !frames_enabled {
                    continue;
                }
                let path = dir.join("frames").join(format!("{observation_id}.{ext}"));
                match fs::write(&path, &bytes) {
                    Ok(()) => {
                        stats.frames.fetch_add(1, Ordering::SeqCst);
                        stats.bytes.fetch_add(bytes.len() as u64, Ordering::SeqCst);
                    }
                    Err(e) => {
                        stats.dropped.fetch_add(1, Ordering::SeqCst);
                        let disk_full = e.raw_os_error() == Some(28)
                            || matches!(
                                e.kind(),
                                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                            );
                        if disk_full {
                            stats.set_fatal(format!("frame write failed (disk full): {e}"));
                        }
                    }
                }
            }
            Msg::Stop { meta, ack } => {
                if let Some(file) = events_file.as_mut() {
                    let _ = file.flush();
                }
                let meta_path = dir.join("meta.json");
                let meta_json = serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".into());
                let result = match fs::write(&meta_path, meta_json) {
                    Ok(()) => {
                        let (_, _, dropped, _bytes) = snapshot(&stats);
                        Ok(RecordSummary {
                            id: dir
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default(),
                            dir: dir.display().to_string(),
                            bytes: dir_size(dir),
                            events: stats.events.load(Ordering::SeqCst),
                            frames: stats.frames.load(Ordering::SeqCst),
                            dropped,
                        })
                    }
                    Err(e) => Err(format!("cannot write meta.json: {e}")),
                };
                let _ = ack.send(result);
                return;
            }
        }
    }
}

/// Mark a recording directory as unclean (called on startup when a previous daemon was killed).
pub fn mark_unclean_if_needed(dir: &Path) {
    let meta_path = dir.join("meta.json");
    if meta_path.exists() {
        if let Ok(raw) = fs::read_to_string(&meta_path) {
            if let Ok(mut value) = serde_json::from_str::<Value>(&raw) {
                if value.get("ended_at").is_none() || value["ended_at"].is_null() {
                    value["unclean"] = Value::Bool(true);
                    let _ = fs::write(
                        &meta_path,
                        serde_json::to_string_pretty(&value).unwrap_or_default(),
                    );
                }
            }
        }
    } else if dir.join("events.jsonl").exists() {
        // Killed mid-recording: no meta.json was ever written.
        let meta = RecordingMeta {
            version: 1,
            started_at: dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            ended_at: None,
            monitors: Vec::new(),
            capabilities: None,
            skydrive_version: crate::api::VERSION.to_string(),
            dropped: 0,
            unclean: true,
            include_text: false,
            frames: true,
        };
        let _ = fs::write(
            &meta_path,
            serde_json::to_string_pretty(&meta).unwrap_or_default(),
        );
    }
}

/// Mark a recording directory unclean on daemon start (crash recovery helper).
pub fn mark_stale_unclean(recordings_dir: &Path) {
    let Ok(read) = fs::read_dir(recordings_dir) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            mark_unclean_if_needed(&path);
        }
    }
}

/// Recorded `detail` redaction helper: typed text length only by default.
pub fn redacted_type_detail(action_kind: &str, text: &str, include_text: bool) -> Value {
    if include_text {
        serde_json::json!({"action": action_kind, "text": text})
    } else {
        serde_json::json!({
            "action": action_kind,
            "type": {"text_len": text.chars().count(), "kind": "text"}
        })
    }
}
