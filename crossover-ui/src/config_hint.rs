//! Read the daemon's release binding as an advisory hint. The daemon owns it.
use std::path::PathBuf;

use input_event::scancode::Linux;

#[derive(Debug, PartialEq, Eq)]
pub struct ReleaseHint {
    pub instruction: &'static str,
    pub keys: Vec<String>,
}

pub fn release_hint() -> ReleaseHint {
    config_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .as_deref()
        .and_then(parse_hint)
        .unwrap_or_else(default_hint)
}

const META: &str = if cfg!(windows) { "Win" } else { "Super" };

fn default_hint() -> ReleaseHint {
    ReleaseHint {
        instruction: "Hold all four on the left",
        keys: ["Ctrl", "Shift", META, "Alt"].map(str::to_owned).into(),
    }
}

fn parse_hint(content: &str) -> Option<ReleaseHint> {
    let mut doc: toml::Table = content.parse().ok()?;
    let keys = doc.remove("release_bind")?.try_into::<Vec<Linux>>().ok()?;
    if keys.is_empty() {
        return Some(ReleaseHint {
            instruction: "No keys configured",
            keys: Vec::new(),
        });
    }
    Some(ReleaseHint {
        instruction: "Hold all listed keys together",
        keys: keys.into_iter().map(key_display).collect(),
    })
}

fn key_display(key: Linux) -> String {
    match key {
        Linux::KeyLeftCtrl => "Left Ctrl".to_owned(),
        Linux::KeyRightCtrl => "Right Ctrl".to_owned(),
        Linux::KeyLeftShift => "Left Shift".to_owned(),
        Linux::KeyRightShift => "Right Shift".to_owned(),
        Linux::KeyLeftMeta => format!("Left {META}"),
        Linux::KeyRightmeta => format!("Right {META}"),
        Linux::KeyLeftAlt => "Left Alt".to_owned(),
        Linux::KeyRightalt => "Right Alt".to_owned(),
        Linux::KeyEsc => "Esc".to_owned(),
        other => {
            let name = format!("{other:?}");
            let name = name.strip_prefix("Key").unwrap_or(&name);
            let mut label = String::new();
            for (index, ch) in name.chars().enumerate() {
                if index != 0
                    && ch.is_ascii_uppercase()
                    && name
                        .as_bytes()
                        .get(index - 1)
                        .is_some_and(u8::is_ascii_lowercase)
                {
                    label.push(' ');
                }
                label.push(ch);
            }
            label
        }
    }
}

fn config_path() -> Option<PathBuf> {
    #[cfg(unix)]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|path| PathBuf::from(path).join(".config")))?;
    #[cfg(not(unix))]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE").map(|path| PathBuf::from(path).join(".config"))
        })?;
    Some(base.join("lan-mouse").join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_nonmodifier_keys_are_displayed_as_one_chord() {
        let hint =
            parse_hint(r#"release_bind = ["KeyRightCtrl", "KeyF10", "KeyCapsLock"]"#).unwrap();
        assert_eq!(hint.instruction, "Hold all listed keys together");
        assert_eq!(hint.keys, ["Right Ctrl", "F10", "Caps Lock"]);
    }
}
