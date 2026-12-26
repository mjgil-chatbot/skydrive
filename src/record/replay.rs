// 0BSD — see LICENSE.
//! §8.2 replay: reads a recording back, never touches the desktop.

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::api::{ApiError, FactKind};
use crate::record::reader::LoadedRecording;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    None,
    OnChange,
    All,
}

#[derive(Debug, Clone)]
pub struct ReplayOptions {
    pub json: bool,
    pub frames: FrameMode,
    pub open: bool,
    pub speed: Option<f64>,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            json: false,
            frames: FrameMode::OnChange,
            open: false,
            speed: None,
        }
    }
}

/// JSON view: event stream plus the observation_id -> frame path map.
pub fn render_json(rec: &LoadedRecording, frames: FrameMode) -> Value {
    let selected: Vec<Value> = rec
        .events
        .iter()
        .filter(|fact| frame_selected(rec, fact, frames))
        .map(|fact| {
            let mut v = serde_json::to_value(fact).unwrap_or(Value::Null);
            if let (Some(obj), Some(id)) = (v.as_object_mut(), fact.observation_id.as_ref()) {
                if let Some(path) = rec.frames.get(id) {
                    obj.insert("frame".into(), Value::String(path.display().to_string()));
                }
            }
            v
        })
        .collect();
    let frame_map: serde_json::Map<String, Value> = rec
        .frames
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.display().to_string())))
        .collect();
    json!({
        "ok": true,
        "dir": rec.dir.display().to_string(),
        "unclean": rec.unclean,
        "events": selected,
        "event_count": rec.events.len(),
        "frames": frame_map,
        "skipped_lines": rec.skipped_lines,
        "meta": rec.meta,
    })
}

fn frame_selected(
    rec: &LoadedRecording,
    fact: &crate::api::SessionFact,
    frames: FrameMode,
) -> bool {
    match frames {
        FrameMode::All => true,
        FrameMode::None => fact.kind != FactKind::Observe,
        FrameMode::OnChange => {
            if fact.kind != FactKind::Observe {
                return true;
            }
            match fact.observation_id.as_ref() {
                Some(id) => rec.frames.contains_key(id),
                None => false,
            }
        }
    }
}

/// Plain-text step table.
pub fn render_table(rec: &LoadedRecording) -> String {
    let mut out = Vec::new();
    let _ = render_table_paced(rec, None, &mut out);
    String::from_utf8_lossy(&out).to_string()
}

/// Plain-text step table, optionally paced by `speed` (simulated wall-clock factor
/// over the recorded timestamps). Replay never re-executes input; pacing only
/// changes how fast the table is printed.
pub fn render_table_paced(
    rec: &LoadedRecording,
    speed: Option<f64>,
    out: &mut impl std::io::Write,
) -> std::io::Result<()> {
    writeln!(
        out,
        "recording {} (unclean: {}, events: {}, frames: {})",
        rec.dir.display(),
        rec.unclean,
        rec.events.len(),
        rec.frames.len()
    )?;
    writeln!(
        out,
        "{:>5}  {:<22}  {:<13}  {:<24}  {:<6}  {}",
        "seq", "ts", "kind", "target", "landed", "error"
    )?;
    let factor = speed.filter(|s| *s > 0.0);
    let mut previous_ts: Option<chrono::DateTime<chrono::Utc>> = None;
    for fact in &rec.events {
        if let Some(factor) = factor {
            if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&fact.ts) {
                let ts = ts.with_timezone(&chrono::Utc);
                if let Some(prev) = previous_ts {
                    let gap_ms = (ts - prev).num_milliseconds().max(0) as u64;
                    let sleep_ms = ((gap_ms as f64) / factor).round() as u64;
                    if sleep_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(sleep_ms.min(60_000)));
                    }
                }
                previous_ts = Some(ts);
            }
        }
        writeln!(
            out,
            "{:>5}  {:<22}  {:<13}  {:<24}  {:<6}  {}",
            fact.seq,
            fact.ts,
            fact_kind_str(fact.kind),
            fact.target.clone().unwrap_or_default(),
            match fact.landed {
                Some(true) => "true".to_string(),
                Some(false) => "false".to_string(),
                None => "-".to_string(),
            },
            fact.error.clone().unwrap_or_default(),
        )?;
    }
    out.flush()
}

/// Self-contained static HTML report (no network, no JS).
pub fn render_html(rec: &LoadedRecording, frames: FrameMode) -> String {
    let mut html = String::new();
    let _ = write!(
        html,
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>skydrive replay</title>\
<style>body{{font-family:ui-monospace,Menlo,monospace;background:#111;color:#eee;margin:1.5rem}}\
table{{border-collapse:collapse}}td,th{{border:1px solid #444;padding:2px 6px;font-size:12px}}\
img{{max-width:100%;border:1px solid #444;margin:4px 0}}</style></head><body>"
    );
    let _ = write!(
        html,
        "<h1>skydrive replay</h1><p>{} events, {} frames, unclean: {}</p>",
        rec.events.len(),
        rec.frames.len(),
        rec.unclean
    );
    let _ = write!(
        html,
        "<table><tr><th>seq</th><th>ts</th><th>kind</th><th>target</th><th>landed</th><th>error</th><th>frame</th></tr>"
    );
    for fact in &rec.events {
        let frame = fact
            .observation_id
            .as_ref()
            .and_then(|id| rec.frames.get(id))
            .map(|p| {
                let rel = p.strip_prefix(&rec.dir).unwrap_or(p);
                format!(
                    "<img loading=\"lazy\" src=\"{}\" style=\"max-width:320px\">",
                    escape_html(&rel.display().to_string())
                )
            })
            .unwrap_or_default();
        if frames == FrameMode::None && !frame.is_empty() {
            // still show link only
        }
        let _ = write!(
            html,
            "<tr><td>{}</td><td>{}</td><td>{:?}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            fact.seq,
            escape_html(&fact.ts),
            fact_kind_str(fact.kind),
            escape_html(fact.target.as_deref().unwrap_or("")),
            match fact.landed {
                Some(true) => "true".to_string(),
                Some(false) => "false".to_string(),
                None => "-".to_string(),
            },
            escape_html(fact.error.as_deref().unwrap_or("")),
            frame
        );
    }
    html.push_str("</table></body></html>");
    html
}

fn fact_kind_str(kind: FactKind) -> &'static str {
    match kind {
        FactKind::Start => "start",
        FactKind::StopFinal => "stop_final",
        FactKind::RecordStart => "record_start",
        FactKind::RecordStop => "record_stop",
        FactKind::Observe => "observe",
        FactKind::Act => "act",
        FactKind::ActResult => "act_result",
        FactKind::Degraded => "degraded",
    }
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Write the HTML report next to the recording and return its path.
pub fn write_open_report(
    rec: &LoadedRecording,
    frames: FrameMode,
) -> Result<std::path::PathBuf, ApiError> {
    let path = rec.dir.join("replay.html");
    std::fs::write(&path, render_html(rec, frames))
        .map_err(|e| ApiError::bad_request(format!("cannot write replay report: {e}")))?;
    Ok(path)
}
