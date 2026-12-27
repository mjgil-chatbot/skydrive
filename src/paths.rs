// 0BSD — see LICENSE.
//! All filesystem locations. `SKYDRIVE_HOME` overrides everything (used by tests).

use std::path::PathBuf;

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn override_root() -> Option<PathBuf> {
    std::env::var_os("SKYDRIVE_HOME").map(PathBuf::from)
}

/// Config directory (also the socket directory for personal single-user use).
pub fn support_dir() -> PathBuf {
    if let Some(root) = override_root() {
        return root;
    }
    #[cfg(target_os = "macos")]
    {
        home().join("Library/Application Support/skydrive")
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            PathBuf::from(xdg).join("skydrive")
        } else {
            home().join(".config/skydrive")
        }
    }
}

/// Runtime directory: `$XDG_RUNTIME_DIR/skydrive` when set, else the support dir.
pub fn runtime_dir() -> PathBuf {
    if let Some(root) = override_root() {
        return root;
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let base = PathBuf::from(xdg).join("skydrive");
        if std::env::var_os("SKYDRIVE_FORCE_SUPPORT_SOCKET").is_none() {
            return base;
        }
    }
    support_dir()
}

pub fn config_path() -> PathBuf {
    if let Some(root) = override_root() {
        return root.join("config.toml");
    }
    support_dir().join("config.toml")
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("owner.sock")
}

pub fn lock_path() -> PathBuf {
    runtime_dir().join("owner.lock")
}

pub fn pid_path() -> PathBuf {
    runtime_dir().join("owner.pid")
}

pub fn data_dir() -> PathBuf {
    if let Some(root) = override_root() {
        return root.join("data");
    }
    home().join(".local/share/skydrive")
}

pub fn default_recordings_dir() -> PathBuf {
    data_dir().join("recordings")
}

/// Persisted event log: one `SessionFact` JSON line per observe/act/degraded fact
/// (never images or typed text). Rotated to `events.jsonl.1` past ~2 MB.
pub fn events_log_path() -> PathBuf {
    data_dir().join("events.jsonl")
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/") {
        home().join(rest)
    } else if input == "~" {
        home()
    } else {
        PathBuf::from(input)
    }
}
