// 0BSD — see LICENSE.
//! Pure frontmost-window resolution.
//!
//! macOS exposes three views of "which app/window is in front" —
//! `AXUIElement`'s `AXFocusedApplication`, `NSWorkspace.frontmostApplication()`, and
//! the physical stacking order from `CGWindowListCopyWindowInfo`. They can disagree
//! (e.g. after another process activates an app, or for a daemon running outside the
//! interactive login session). This module picks a winner deterministically and
//! records the disagreement so `desktop_observe` can report both the window it used
//! and a `semantics:frontmost-mismatch` degraded marker.

use crate::api::ActiveWindowOut;

/// One candidate answer to "which window is in front?".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FocusCandidate {
    pub pid: u32,
    pub app: Option<String>,
    pub name: Option<String>,
    /// Bundle path on disk (`/Applications/Terminal.app`).
    pub path: Option<String>,
    pub title: Option<String>,
    pub bounds: Option<[f64; 4]>,
    pub layer: Option<i64>,
    pub window_id: Option<u64>,
}

impl FocusCandidate {
    pub fn new(pid: u32) -> Self {
        Self {
            pid,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FocusInputs {
    /// `AXFocusedApplication` (pid via `AXUIElementGetPid`) and its window attributes.
    pub ax: Option<FocusCandidate>,
    /// `NSWorkspace.frontmostApplication`.
    pub workspace: Option<FocusCandidate>,
    /// First normal-layer on-screen window from `CGWindowListCopyWindowInfo`
    /// (front-to-back order; that is the window pixels actually show on top).
    pub cg: Option<FocusCandidate>,
}

fn mismatch_note(inputs: &FocusInputs) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ax) = &inputs.ax {
        parts.push(format!("ax={}", ax.pid));
    }
    if let Some(ws) = &inputs.workspace {
        parts.push(format!("workspace={}", ws.pid));
    }
    if let Some(cg) = &inputs.cg {
        parts.push(format!("cg={}", cg.pid));
    }
    let distinct: Vec<u32> = {
        let mut pids: Vec<u32> = [
            inputs.ax.as_ref(),
            inputs.workspace.as_ref(),
            inputs.cg.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(|c| c.pid)
        .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    };
    if distinct.len() > 1 {
        Some(parts.join(","))
    } else {
        None
    }
}

/// Resolve the frontmost window: CG stacking order wins, then AX, then NSWorkspace.
pub fn resolve_focus(inputs: &FocusInputs) -> Option<ActiveWindowOut> {
    let (source, picked) = if let Some(cg) = &inputs.cg {
        ("cg", cg)
    } else if let Some(ax) = &inputs.ax {
        ("ax", ax)
    } else if let Some(ws) = &inputs.workspace {
        ("workspace", ws)
    } else {
        return None;
    };

    // Fill gaps from the other candidates, never overriding what the winner reported.
    let mut app = picked.app.clone();
    let mut name = picked.name.clone();
    let mut path = picked.path.clone();
    let mut title = picked.title.clone();
    let mut bounds = picked.bounds.clone();
    let mut layer = picked.layer;
    let mut window_id = picked.window_id;
    for other in [
        inputs.cg.as_ref(),
        inputs.ax.as_ref(),
        inputs.workspace.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if other.pid != picked.pid {
            continue;
        }
        if app.is_none() {
            app = other.app.clone();
        }
        if name.is_none() {
            name = other.name.clone();
        }
        if path.is_none() {
            path = other.path.clone();
        }
        if title.is_none() {
            title = other.title.clone();
        }
        if bounds.is_none() {
            bounds = other.bounds.clone();
        }
        if layer.is_none() {
            layer = other.layer;
        }
        if window_id.is_none() {
            window_id = other.window_id;
        }
    }

    Some(ActiveWindowOut {
        app,
        name,
        path,
        pid: picked.pid,
        title,
        bounds,
        layer,
        window_id,
        source: source.to_string(),
        mismatch: mismatch_note(inputs),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(pid: u32, title: &str) -> FocusCandidate {
        FocusCandidate {
            pid,
            app: Some(format!("app.{pid}")),
            name: Some(format!("App {pid}")),
            path: None,
            title: Some(title.into()),
            bounds: Some([0.0, 0.0, 100.0 * pid as f64, 50.0]),
            layer: Some(0),
            window_id: None,
        }
    }

    #[test]
    fn cg_order_wins_and_records_mismatch() {
        let inputs = FocusInputs {
            ax: Some(cand(10, "AX Window")),
            workspace: Some(cand(10, "AX Window")),
            cg: Some(cand(20, "CG Window")),
        };
        let out = resolve_focus(&inputs).unwrap();
        assert_eq!(out.pid, 20);
        assert_eq!(out.source, "cg");
        assert_eq!(out.title.as_deref(), Some("CG Window"));
        let mismatch = out.mismatch.unwrap();
        assert!(mismatch.contains("ax=10"));
        assert!(mismatch.contains("workspace=10"));
        assert!(mismatch.contains("cg=20"));
    }

    #[test]
    fn agreeing_sources_have_no_mismatch() {
        let inputs = FocusInputs {
            ax: Some(cand(7, "W")),
            workspace: Some(cand(7, "W")),
            cg: Some(cand(7, "W")),
        };
        let out = resolve_focus(&inputs).unwrap();
        assert_eq!(out.pid, 7);
        assert!(out.mismatch.is_none());
    }

    #[test]
    fn falls_back_from_cg_to_ax_to_workspace() {
        let ax = FocusInputs {
            ax: Some(cand(11, "AX")),
            workspace: Some(cand(12, "WS")),
            cg: None,
        };
        let out = resolve_focus(&ax).unwrap();
        assert_eq!(out.source, "ax");
        assert_eq!(out.pid, 11);
        assert!(out.mismatch.unwrap().contains("workspace=12"));

        let ws = FocusInputs {
            ax: None,
            workspace: Some(cand(12, "WS")),
            cg: None,
        };
        let out = resolve_focus(&ws).unwrap();
        assert_eq!(out.source, "workspace");
        assert_eq!(out.pid, 12);
        assert!(out.mismatch.is_none());
    }

    #[test]
    fn no_candidates_returns_none() {
        assert!(resolve_focus(&FocusInputs::default()).is_none());
    }

    #[test]
    fn gaps_are_filled_from_matching_candidates() {
        let mut ax = FocusCandidate::new(5);
        ax.title = Some("From AX".into());
        let mut cg = FocusCandidate::new(5);
        cg.bounds = Some([1.0, 2.0, 30.0, 40.0]);
        cg.layer = Some(0);
        let out = resolve_focus(&FocusInputs {
            ax: Some(ax),
            workspace: Some(FocusCandidate::new(5)),
            cg: Some(cg),
        })
        .unwrap();
        assert_eq!(out.source, "cg");
        assert_eq!(out.title.as_deref(), Some("From AX"));
        assert_eq!(out.bounds, Some([1.0, 2.0, 30.0, 40.0]));
    }
}
