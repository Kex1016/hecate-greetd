//! A user's output profiles, for the login screen.
//!
//! hecate keeps what Settings › displays (Orrery) sets in an output state file,
//! `$XDG_STATE_HOME/hecate/outputs.toml`: one profile per set of connected monitors, each named
//! by make, model and serial, laid over the config's `[outputs]` whenever that set is plugged
//! in. `sync` copies it into the user's export next to `compositor.json`; the login screen
//! hands a copy to its own hecate as that hecate's state file, so the screen you log in on is
//! laid out the way you left it, on whatever port it is.
//!
//! The file is the user's, so both sides read it the same careful way: no symlink, at most
//! [`MAX`] bytes, and only the keys an output table has, each checked; anything else is left
//! out. What comes out is written back as TOML hecate reads.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sys;

/// A state file is a few kilobytes; this is far more than a real one needs.
pub const MAX: u64 = 256 << 10;
const MAX_PROFILES: usize = 64;
const MAX_MONITORS: usize = 16;
const MAX_NAME: usize = 200;

/// The name of the copy in an export.
pub const FILE: &str = "outputs.toml";

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StateFile {
    pub version: u32,
    pub last: Vec<String>,
    #[serde(rename = "profile")]
    pub profiles: Vec<Profile>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub monitors: Vec<String>,
    pub connectors: BTreeMap<String, String>,
    pub outputs: BTreeMap<String, Output>,
}

/// The keys of `[outputs."<name>"]` a profile holds, nothing else.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Output {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<[i32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adaptive_sync: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_at_startup: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<Mirror>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror_scaling: Option<String>,
}

/// `mirror = "<monitor>"` or `mirror = false`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Mirror {
    Off(bool),
    Of(String),
}

fn name_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_NAME && !s.chars().any(char::is_control)
}

/// `2560x1440`, `2560x1440@143.912`.
fn mode_ok(s: &str) -> bool {
    let (size, rate) = match s.split_once('@') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let size_ok = size.split_once('x').is_some_and(|(w, h)| {
        w.parse::<u32>().is_ok_and(|w| w > 0 && w <= 16384)
            && h.parse::<u32>().is_ok_and(|h| h > 0 && h <= 16384)
    });
    let rate_ok = rate.is_none_or(|r| r.parse::<f64>().is_ok_and(|r| r > 0.0 && r <= 1000.0));
    size_ok && rate_ok
}

impl Output {
    /// The output with every value that isn't one hecate takes left out.
    fn checked(self) -> Output {
        Output {
            enable: self.enable,
            mode: self.mode.filter(|m| mode_ok(m)),
            position: self
                .position
                .filter(|p| p.iter().all(|v| v.unsigned_abs() <= 1 << 16)),
            scale: self.scale.filter(|s| (0.25..=10.0).contains(s)),
            transform: self.transform.filter(|t| {
                matches!(
                    t.as_str(),
                    "normal"
                        | "90"
                        | "180"
                        | "270"
                        | "flipped"
                        | "flipped-90"
                        | "flipped-180"
                        | "flipped-270"
                )
            }),
            adaptive_sync: self
                .adaptive_sync
                .filter(|v| matches!(v.as_str(), "off" | "on" | "fullscreen")),
            focus_at_startup: self.focus_at_startup,
            mirror: self.mirror.filter(|m| match m {
                Mirror::Off(b) => !b,
                Mirror::Of(name) => name_ok(name),
            }),
            mirror_scaling: self
                .mirror_scaling
                .filter(|v| matches!(v.as_str(), "fit" | "stretch")),
        }
    }
}

impl StateFile {
    /// Parses a state file and keeps what checks out. None when it isn't TOML or holds no
    /// profile.
    pub fn parse(text: &str) -> Option<StateFile> {
        // only the tables named here are read; a key hecate adds later is simply left out
        let raw: StateFile = toml::from_str(text).ok()?;
        let profiles: Vec<Profile> = raw
            .profiles
            .into_iter()
            .take(MAX_PROFILES)
            .filter_map(|p| {
                let mut monitors: Vec<String> =
                    p.monitors.into_iter().filter(|m| name_ok(m)).collect();
                monitors.sort();
                monitors.dedup();
                if monitors.is_empty() || monitors.len() > MAX_MONITORS {
                    return None;
                }
                let connectors = p
                    .connectors
                    .into_iter()
                    .filter(|(m, c)| monitors.contains(m) && name_ok(c))
                    .collect();
                let outputs = p
                    .outputs
                    .into_iter()
                    .filter(|(m, _)| monitors.contains(m))
                    .map(|(m, o)| (m, o.checked()))
                    .collect();
                Some(Profile {
                    monitors,
                    connectors,
                    outputs,
                })
            })
            .collect();
        if profiles.is_empty() {
            return None;
        }
        let last = if profiles.iter().any(|p| p.monitors == raw.last) {
            raw.last
        } else {
            Vec::new()
        };
        Some(StateFile {
            version: 1,
            last,
            profiles,
        })
    }

    pub fn to_toml(&self) -> String {
        let body = toml::to_string(self).unwrap_or_default();
        format!(
            "# A copy of a user's output profiles for the login screen (hecate-greetd).\n\n{body}"
        )
    }
}

/// Reads a state file the careful way: a plain file (no symlink), at most [`MAX`] bytes.
pub fn read(path: &Path) -> Option<StateFile> {
    let (_, data) = sys::read_limited(path, MAX)?;
    StateFile::parse(std::str::from_utf8(&data).ok()?)
}

/// Where the user's hecate keeps the file: `output_state.path` from its config (`~/`
/// expanded), else `$XDG_STATE_HOME/hecate/outputs.toml`. None when the config turns it off.
pub fn user_path(config: Option<&Value>, home: &Path, state_home: &Path) -> Option<PathBuf> {
    let os = config.and_then(|c| c.get("output_state"));
    if os.and_then(|o| o.get("enable")).and_then(Value::as_bool) == Some(false) {
        return None;
    }
    match os.and_then(|o| o.get("path")).and_then(Value::as_str) {
        Some(p) if p == "~" || p.starts_with("~/") => {
            Some(home.join(p.trim_start_matches('~').trim_start_matches('/')))
        }
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => Some(state_home.join("hecate/outputs.toml")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    const FILE_TEXT: &str = r#"# hecate's output profiles
version = 1
last = ["LG 27GP850 104NT", "LG OLED55 "]

[[profile]]
monitors = ["LG OLED55 ", "LG 27GP850 104NT"]

[profile.connectors]
"LG 27GP850 104NT" = "DP-1"
"LG OLED55 " = "HDMI-A-1"

[profile.outputs."LG 27GP850 104NT"]
enable = true
mode = "2560x1440@165.000"
position = [0, 0]
scale = 1.0
transform = "normal"
adaptive_sync = "fullscreen"
focus_at_startup = true
autostart = "rm -rf /"

[profile.outputs."LG OLED55 "]
mode = "3840x2160@60.000; rm"
scale = 99.0
mirror = "LG 27GP850 104NT"
mirror_scaling = "fit"
transform = "sideways"

[[profile]]
monitors = []
"#;

    #[test]
    fn keeps_what_hecate_takes_and_drops_the_rest() {
        let f = StateFile::parse(FILE_TEXT).unwrap();
        assert_eq!(f.profiles.len(), 1, "an empty set is no profile");
        let p = &f.profiles[0];
        assert_eq!(
            p.monitors,
            ["LG 27GP850 104NT", "LG OLED55 "],
            "sorted, as hecate keys them"
        );
        assert_eq!(f.last, p.monitors);
        let main = &p.outputs["LG 27GP850 104NT"];
        assert_eq!(main.mode.as_deref(), Some("2560x1440@165.000"));
        assert_eq!(main.adaptive_sync.as_deref(), Some("fullscreen"));
        let tv = &p.outputs["LG OLED55 "];
        assert_eq!(tv.mode, None, "not a mode");
        assert_eq!(tv.scale, None, "out of range");
        assert_eq!(tv.transform, None);
        assert_eq!(tv.mirror, Some(Mirror::Of("LG 27GP850 104NT".into())));
        let text = f.to_toml();
        assert!(
            !text.contains("autostart") && !text.contains("rm -rf") && !text.contains("; rm"),
            "{text}"
        );
        // and it reads back the same
        assert_eq!(StateFile::parse(&text), Some(f));
    }

    #[test]
    fn mirror_false_survives_and_true_does_not() {
        let t = "[[profile]]\nmonitors = [\"a\"]\n[profile.outputs.a]\nmirror = false\n[[profile]]\nmonitors = [\"b\"]\n[profile.outputs.b]\nmirror = true\n";
        let f = StateFile::parse(t).unwrap();
        assert_eq!(f.profiles[0].outputs["a"].mirror, Some(Mirror::Off(false)));
        assert_eq!(f.profiles[1].outputs["b"].mirror, None);
    }

    #[test]
    fn nothing_usable_is_none() {
        assert_eq!(StateFile::parse("not toml ["), None);
        assert_eq!(StateFile::parse("version = 1\n"), None);
    }

    #[test]
    fn reads_no_symlink_and_nothing_huge() {
        let dir =
            std::env::temp_dir().join(format!("hecate-greetd-outputs-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.toml");
        fs::write(&real, FILE_TEXT).unwrap();
        assert!(read(&real).is_some());
        let link = dir.join("link.toml");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read(&link).is_none());
        let big = dir.join("big.toml");
        fs::write(&big, format!("{FILE_TEXT}\n# {}", "x".repeat(MAX as usize))).unwrap();
        assert!(read(&big).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_path_follows_the_config() {
        let home = Path::new("/home/u");
        let state = Path::new("/home/u/.local/state");
        assert_eq!(
            user_path(None, home, state),
            Some(PathBuf::from("/home/u/.local/state/hecate/outputs.toml"))
        );
        let cfg = json!({ "output_state": { "enable": true, "path": "~/displays.toml" } });
        assert_eq!(
            user_path(Some(&cfg), home, state),
            Some(PathBuf::from("/home/u/displays.toml"))
        );
        let off = json!({ "output_state": { "enable": false } });
        assert_eq!(user_path(Some(&off), home, state), None);
    }

    /// The file is the user's to swap at any moment: whatever was checked is what is read.
    #[test]
    fn a_file_swapped_while_it_is_read_is_never_followed() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("hg-outputs-swap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (path, other) = (dir.join("outputs.toml"), dir.join("not-theirs.toml"));
        fs::write(&other, "[[profile]]\nmonitors = [\"secret\"]\n").unwrap();
        fs::write(&path, "[[profile]]\nmonitors = [\"mine\"]\n").unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let next = dir.join("next");
                while !stop.load(Ordering::Relaxed) {
                    symlink(&other, &next).unwrap();
                    fs::rename(&next, &path).unwrap();
                    fs::write(&next, "[[profile]]\nmonitors = [\"mine\"]\n").unwrap();
                    fs::rename(&next, &path).unwrap();
                }
            });
            let mut stolen = 0;
            for _ in 0..20_000 {
                if read(&path).is_some_and(|f| f.profiles[0].monitors == ["secret"]) {
                    stolen += 1;
                }
            }
            stop.store(true, Ordering::Relaxed);
            assert_eq!(stolen, 0);
        });
        fs::remove_dir_all(&dir).unwrap();
    }
}
