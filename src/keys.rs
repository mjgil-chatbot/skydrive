// 0BSD — see LICENSE.
//! Chord normalization shared by every platform input backend.

use crate::api::ApiError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Meta,
}

impl Modifier {
    pub fn name(self) -> &'static str {
        match self {
            Modifier::Ctrl => "ctrl",
            Modifier::Shift => "shift",
            Modifier::Alt => "alt",
            Modifier::Meta => "meta",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<Modifier>,
    /// Canonical key token: a lowercase character, or a named key (`enter`, `tab`, ...).
    pub key: String,
    /// True when the chord held nothing but modifiers (e.g. `["ctrl"]`).
    pub key_is_modifier: bool,
}

fn parse_modifier(part: &str) -> Option<Modifier> {
    match part.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(Modifier::Ctrl),
        "shift" => Some(Modifier::Shift),
        "alt" | "option" | "opt" => Some(Modifier::Alt),
        "cmd" | "command" | "meta" | "super" | "win" => Some(Modifier::Meta),
        _ => None,
    }
}

fn canonical_key(part: &str) -> Result<String, ApiError> {
    let lower = part.to_ascii_lowercase();
    let named: Option<&'static str> = match lower.as_str() {
        "return" | "enter" => Some("enter"),
        "escape" | "esc" => Some("esc"),
        "del" | "backspace" => Some("backspace"),
        "forwarddelete" | "delete" => Some("delete"),
        "arrowup" | "up" => Some("up"),
        "arrowdown" | "down" => Some("down"),
        "arrowleft" | "left" => Some("left"),
        "arrowright" | "right" => Some("right"),
        "page_up" | "pageup" => Some("pageup"),
        "page_down" | "pagedown" => Some("pagedown"),
        "spacebar" | "space" => Some("space"),
        "tab" => Some("tab"),
        "home" => Some("home"),
        "end" => Some("end"),
        "minus" => Some("-"),
        "equal" => Some("="),
        "comma" => Some(","),
        "period" | "dot" => Some("."),
        "slash" => Some("/"),
        "backslash" => Some("\\"),
        "semicolon" => Some(";"),
        "quote" => Some("'"),
        "backtick" | "grave" => Some("`"),
        _ => None,
    };
    if let Some(k) = named {
        return Ok(k.to_string());
    }
    let chars: Vec<char> = part.chars().collect();
    if chars.len() == 1 {
        return Ok(chars[0].to_ascii_lowercase().to_string());
    }
    Err(ApiError::bad_request(format!("unknown key: {part}")))
}

/// Parse a chord like `["ctrl", "shift", "t"]`.
pub fn parse_chord(parts: &[String]) -> Result<Chord, ApiError> {
    if parts.is_empty() {
        return Err(ApiError::bad_request("chord must not be empty"));
    }
    // Every part except the last must be a modifier.
    let mut modifiers = Vec::new();
    for part in &parts[..parts.len() - 1] {
        match parse_modifier(part) {
            Some(m) => {
                if modifiers.contains(&m) {
                    return Err(ApiError::bad_request(format!(
                        "duplicate modifier '{part}' in chord"
                    )));
                }
                modifiers.push(m);
            }
            None => {
                return Err(ApiError::bad_request(format!(
                    "'{part}' is not a modifier (expected ctrl|shift|alt|meta)"
                )));
            }
        }
    }
    let last = parts[parts.len() - 1].as_str();
    if let Some(m) = parse_modifier(last) {
        if modifiers.contains(&m) {
            return Err(ApiError::bad_request(format!(
                "duplicate modifier '{last}' in chord"
            )));
        }
        // Allow a bare modifier chord such as ["ctrl"] for hold/release.
        return Ok(Chord {
            modifiers,
            key: m.name().to_string(),
            key_is_modifier: true,
        });
    }
    let key = canonical_key(last)?;
    Ok(Chord {
        modifiers,
        key,
        key_is_modifier: false,
    })
}

/// True when `key` is a single printable character (used for typing shortcuts).
pub fn is_printable_single(key: &str) -> bool {
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => !c.is_control(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(parts: &[&str]) -> Result<Chord, ApiError> {
        parse_chord(&parts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_plain_key() {
        let c = chord(&["a"]).unwrap();
        assert!(c.modifiers.is_empty());
        assert_eq!(c.key, "a");
        assert!(!c.key_is_modifier);
    }

    #[test]
    fn parses_modifiers_and_aliases() {
        let c = chord(&["Control", "SHIFT", "Option", "command", "T"]).unwrap();
        assert_eq!(
            c.modifiers,
            vec![
                Modifier::Ctrl,
                Modifier::Shift,
                Modifier::Alt,
                Modifier::Meta
            ]
        );
        assert_eq!(c.key, "t");
    }

    #[test]
    fn parses_named_keys() {
        assert_eq!(chord(&["Return"]).unwrap().key, "enter");
        assert_eq!(chord(&["ESC"]).unwrap().key, "esc");
        assert_eq!(chord(&["page_up"]).unwrap().key, "pageup");
        assert_eq!(chord(&["ctrl", "ArrowDown"]).unwrap().key, "down");
    }

    #[test]
    fn bare_modifier_is_allowed() {
        let c = chord(&["ctrl"]).unwrap();
        assert!(c.key_is_modifier);
        assert_eq!(c.key, "ctrl");
    }

    #[test]
    fn rejects_non_modifier_before_last() {
        assert!(chord(&["a", "b"]).is_err());
        assert!(chord(&[]).is_err());
        assert!(chord(&["ctrl", "notakey"]).is_err());
        assert!(chord(&["ctrl", "ctrl", "a"]).is_err());
    }
}
