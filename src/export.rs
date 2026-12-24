//! A user's export: what the login screen takes from them.
//!
//! The login screen looks the same for everyone: hecate's blobs and the haiiro kit. What comes
//! along per user is their keyboard and monitor layout, their accessibility settings, their
//! name and their avatar. The greeter can't
//! read home directories, so `hecate-greetd sync` (run by the user's shell) copies those into
//! `<state>/users/<user>/`, a directory the user owns and the `greeter` group can read (setgid,
//! created by the NixOS module):
//!
//! ```text
//! users/<user>/
//!   current -> home-<time>      the latest snapshot, swapped atomically
//!   home-<time>/
//!     .face                     avatar
//!     compositor.json           hecate settings for the login screen (outputs, keyboard, ...)
//!     outputs.toml              the output profiles Settings › displays keeps (see `outputs`)
//!     accessibility.json        the shell's accessibility switches (text size, contrast)
//!     profile.json              the name their shell shows them by, and what they set for the
//!                               login screen itself
//!     manifest.json
//!   blobs.json                  where the session's hecate left its blobs, written by hecate
//!                               itself (`background.blobs.save`) when it exits, which the
//!                               login screen carries on from after a logout
//! ```
//!
//! Everything in there is the user's to write, so the greeter treats it as untrusted: it checks
//! ownership, never follows symlinks, caps sizes and only takes a few compositor tables.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::outputs;
use crate::sys::{self, Passwd};

/// Compositor tables the login screen takes from a user: where their monitors are and how
/// their keyboard and pointer are set up. How it looks is not theirs to say (the blobs run
/// for everyone), and anything else (autostart, binds, environment, rules) could run commands
/// as the greeter, so it never gets through.
pub const COMPOSITOR_KEYS_DISPLAYS: &[&str] = &["outputs"];
pub const COMPOSITOR_KEYS_INPUT: &[&str] = &["keyboard", "input", "cursor"];
/// Zoom, colour filters and the key helpers. Shared whatever the two switches above say: who
/// needs them needs them to log in.
pub const COMPOSITOR_KEYS_ACCESSIBILITY: &[&str] = &["accessibility"];

/// The shell's own accessibility settings in a snapshot.
const ACCESSIBILITY_FILE: &str = "accessibility.json";

/// The user's name and login screen settings in a snapshot.
const PROFILE_FILE: &str = "profile.json";
/// The longest name shown, in characters.
const MAX_SHOWN_NAME: usize = 64;

/// Also the largest avatar the login screen loads.
pub const MAX_SMALL: u64 = 4 << 20;
/// A few kilobytes per monitor; anything bigger isn't hecate's.
const MAX_BLOBS: u64 = 1 << 20;

/// What earlier versions kept in an export (wallpapers and desktop pictures).
const LEGACY_DIRS: &[&str] = &["files", "splash"];

pub fn export_dir(user: &str) -> PathBuf {
    sys::users_dir().join(user)
}

fn now() -> (u64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs(), d.subsec_nanos())
}

// ---------------------------------------------------------------------------------------------
// Reading an export (greeter side)

/// The user's current snapshot, if the export exists and is really theirs.
pub fn snapshot(user: &Passwd) -> Option<PathBuf> {
    let dir = export_dir(&user.name);
    if !sys::is_owned_dir(&dir, user.uid) {
        return None;
    }
    let target = fs::read_link(dir.join("current")).ok()?;
    let name = target.to_str()?;
    // Only a sibling `home-<digits>` directory, nothing that points elsewhere.
    let digits = name.strip_prefix("home-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let snap = dir.join(name);
    sys::is_owned_dir(&snap, user.uid).then_some(snap)
}

/// The output profiles in a snapshot, checked again: the export is the user's to write.
pub fn output_profiles(snap: &Path) -> Option<outputs::StateFile> {
    outputs::read(&snap.join(outputs::FILE))
}

/// The avatar in a snapshot. The file is the user's to swap at any time: the login screen gets a
/// copy ([`crate::sessions::copy_avatars`]), never this path.
pub fn avatar(snap: &Path) -> Option<PathBuf> {
    [".face", ".face.icon"]
        .iter()
        .map(|n| snap.join(n))
        .find(|p| {
            fs::symlink_metadata(p)
                .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= MAX_SMALL)
        })
}

/// The user's compositor settings, reduced to the tables the login screen accepts.
pub fn compositor_fragment(snap: &Path) -> Value {
    let Some(Value::Object(map)) = sys::read_json_limited(&snap.join("compositor.json"), 1 << 20)
    else {
        return json!({});
    };
    let allowed: Vec<&str> = COMPOSITOR_KEYS_DISPLAYS
        .iter()
        .chain(COMPOSITOR_KEYS_INPUT)
        .chain(COMPOSITOR_KEYS_ACCESSIBILITY)
        .copied()
        .collect();
    Value::Object(
        map.into_iter()
            .filter(|(k, v)| allowed.contains(&k.as_str()) && v.is_object())
            .collect(),
    )
}

/// The shell's accessibility settings in a snapshot, checked again.
pub fn accessibility(snap: &Path) -> Map<String, Value> {
    sys::read_json_limited(&snap.join(ACCESSIBILITY_FILE), 64 << 10)
        .map(|v| switches(&v))
        .unwrap_or_default()
}

/// The switches and choices of an accessibility section: booleans, numbers and short plain
/// words. A path, a command or anything nested is not one.
fn switches(section: &Value) -> Map<String, Value> {
    let plain = |v: &Value| match v {
        Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => {
            s.len() <= 32
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }
        _ => false,
    };
    section
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| plain(v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// What a user says about themself and the login screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    /// `profile.displayName` in the shell. /etc/passwd has a name too, but NixOS writes that
    /// one over on every rebuild.
    pub name: Option<String>,
    /// `motion.reduced`.
    pub reduced_motion: bool,
    pub screen: ScreenPrefs,
}

/// The `greeter` settings that are about the login screen itself, where they are set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenPrefs {
    /// `greeter.screenOff`: seconds without input before the monitors go off, 0 for never.
    pub screen_off: Option<u32>,
    /// `greeter.listUsers`: offer the users by name.
    pub list_users: Option<bool>,
}

/// No sooner than this: the monitors must be on long enough to read the screen.
const MIN_SCREEN_OFF: u64 = 30;
const MAX_SCREEN_OFF: u64 = 24 * 3600;

impl ScreenPrefs {
    /// From a shell config.
    pub fn read(config: &Value) -> ScreenPrefs {
        let greeter = &config["greeter"];
        ScreenPrefs {
            screen_off: greeter["screenOff"].as_u64().map(|s| match s {
                0 => 0,
                s => s.clamp(MIN_SCREEN_OFF, MAX_SCREEN_OFF) as u32,
            }),
            list_users: greeter["listUsers"].as_bool(),
        }
    }
}

impl Profile {
    /// From a shell config, or from the parts of one a snapshot keeps.
    fn read(config: &Value) -> Profile {
        Profile {
            name: config["profile"]["displayName"]
                .as_str()
                .and_then(shown_name),
            reduced_motion: config["motion"]["reduced"].as_bool().unwrap_or(false),
            screen: ScreenPrefs::read(config),
        }
    }

    /// The same parts, the way the shell's config has them.
    fn write(&self) -> Value {
        let mut out = json!({ "motion": { "reduced": self.reduced_motion } });
        if let Some(name) = &self.name {
            out["profile"] = json!({ "displayName": name });
        }
        if let Some(s) = self.screen.screen_off {
            out["greeter"]["screenOff"] = json!(s);
        }
        if let Some(b) = self.screen.list_users {
            out["greeter"]["listUsers"] = json!(b);
        }
        out
    }
}

/// A name fit to show: one line, no control characters and none that turn the text around, not
/// too long. `None` when nothing is left.
fn shown_name(name: &str) -> Option<String> {
    let clean: String = name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
        })
        .take(MAX_SHOWN_NAME)
        .collect();
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.to_owned())
}

/// The profile in a snapshot, checked again.
pub fn profile(snap: &Path) -> Profile {
    sys::read_json_limited(&snap.join(PROFILE_FILE), 64 << 10)
        .map(|v| Profile::read(&v))
        .unwrap_or_default()
}

/// Where the user's session left its blobs (hecate's `background.blobs.save`, pointed here by
/// their config), if the file is really theirs and looks like what hecate writes.
pub fn session_blobs(user: &Passwd) -> Option<Value> {
    blobs_in(&export_dir(&user.name), user.uid)
}

fn blobs_in(dir: &Path, uid: u32) -> Option<Value> {
    if !sys::is_owned_dir(dir, uid) {
        return None;
    }
    let (meta, data) = sys::read_limited(&dir.join("blobs.json"), MAX_BLOBS)?;
    if meta.uid() != uid {
        return None;
    }
    serde_json::from_slice(&data)
        .ok()
        .filter(|v: &Value| v["outputs"].is_array())
}

// ---------------------------------------------------------------------------------------------
// Writing an export (user side): `hecate-greetd sync`

fn xdg(var: &str, home: &Path, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(fallback))
}

fn not_set_up(dir: &Path, user: &str) -> io::Error {
    io::Error::other(format!(
        "{} isn't set up for {user}. Enable services.hecate-greetd on NixOS (it creates it for every normal user), or create it: sudo install -d -m 2750 -o {user} -g greeter {}",
        dir.display(),
        dir.display()
    ))
}

pub fn sync() -> io::Result<Value> {
    let me = sys::current_user()?;
    let dir = export_dir(&me.name);
    if !sys::is_owned_dir(&dir, me.uid) {
        return Err(not_set_up(&dir, &me.name));
    }

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| me.home.clone());
    let config_home = xdg("XDG_CONFIG_HOME", &home, ".config");

    // The shell's switches: share at all, and which of the two layouts.
    let shell_config_path = config_home.join("illogical-impulse/config.json");
    let shell_config = sys::read_json_limited(&shell_config_path, MAX_SMALL)
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let greeter = shell_config.get("greeter").cloned().unwrap_or(json!({}));
    let flag = |key: &str| greeter.get(key).and_then(Value::as_bool).unwrap_or(true);

    if !flag("share") {
        clear(&dir)?;
        let status = json!({ "shared": false, "user": me.name, "synced_at": now().0 });
        sys::write_json(&dir.join("manifest.json"), &status, 0o640)?;
        return Ok(status);
    }

    // hecate settings from the running compositor (Nix config + the shell's hecate page).
    let running = running_compositor_config();
    let (secs, nanos) = now();
    let snap_name = format!("home-{secs}{nanos:09}");
    let snap = dir.join(&snap_name);
    let result = (|| -> io::Result<Value> {
        fs::create_dir_all(&snap)?;

        let mut avatar = false;
        for face in [".face", ".face.icon"] {
            let src = home.join(face);
            if fs::metadata(&src).is_ok_and(|m| m.is_file() && m.len() <= MAX_SMALL) {
                copy_readable(&src, &snap.join(face))?;
                avatar = true;
                break;
            }
        }

        let mut keys: Vec<&str> = Vec::new();
        if flag("displays") {
            keys.extend(COMPOSITOR_KEYS_DISPLAYS);
        }
        if flag("input") {
            keys.extend(COMPOSITOR_KEYS_INPUT);
        }
        keys.extend(COMPOSITOR_KEYS_ACCESSIBILITY);
        let compositor = match &running {
            Some(cfg) => pick(cfg, &keys),
            // Not in a hecate session (a TTY, ssh): keep what the last sync found.
            None => snapshot(&me)
                .map(|old| pick(&compositor_fragment(&old), &keys))
                .unwrap_or_else(|| json!({})),
        };
        sys::write_json(&snap.join("compositor.json"), &compositor, 0o640)?;
        let accessibility = shell_config
            .get("accessibility")
            .map(switches)
            .unwrap_or_default();
        sys::write_json(
            &snap.join(ACCESSIBILITY_FILE),
            &Value::Object(accessibility),
            0o640,
        )?;

        let profile = Profile::read(&shell_config);
        sys::write_json(&snap.join(PROFILE_FILE), &profile.write(), 0o640)?;

        // The profiles Settings › displays keeps, so the login screen lays out the same
        // monitors the same way, by make and serial rather than by port.
        let mut profiles = 0;
        if flag("displays") {
            let state_home = xdg("XDG_STATE_HOME", &home, ".local/state");
            if let Some(file) = outputs::user_path(running.as_ref(), &home, &state_home)
                .and_then(|p| outputs::read(&p))
            {
                profiles = file.profiles.len();
                sys::write_atomic(&snap.join(outputs::FILE), file.to_toml().as_bytes(), 0o640)?;
            }
        }

        let outputs: Vec<String> = compositor
            .get("outputs")
            .and_then(Value::as_object)
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        let status = json!({
            "shared": true,
            "user": me.name,
            "synced_at": secs,
            "files": u32::from(avatar),
            "avatar": avatar,
            "name": profile.name,
            "outputs": outputs,
            "profiles": profiles,
            "keyboard": compositor.get("keyboard").and_then(|k| k.get("layout")).cloned().unwrap_or(Value::Null),
        });
        sys::write_json(&snap.join("manifest.json"), &status, 0o640)?;
        set_tree_perms(&snap)?;

        // Swap `current` over to the new snapshot in one rename.
        let tmp_link = dir.join(format!(".current.{}", std::process::id()));
        let _ = fs::remove_file(&tmp_link);
        symlink(&snap_name, &tmp_link)?;
        fs::rename(&tmp_link, dir.join("current"))?;

        prune(&dir, &snap_name);
        Ok(status)
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&snap);
    }
    result
}

/// Stop sharing: remove everything but the directory itself.
fn clear(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Old snapshots, and what earlier versions kept here.
fn prune(dir: &Path, keep_snap: &str) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let old_snap = name.starts_with("home-") && name != keep_snap;
            if (old_snap || LEGACY_DIRS.contains(&name.as_ref()))
                && entry.file_type().is_ok_and(|t| t.is_dir())
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

fn set_tree_perms(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o2750))?;
        for entry in fs::read_dir(path)? {
            set_tree_perms(&entry?.path())?;
        }
    } else if meta.is_file() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o640))?;
    }
    Ok(())
}

fn copy_readable(from: &Path, to: &Path) -> io::Result<()> {
    let data = fs::read(from)?;
    sys::write_atomic(to, &data, 0o640)
}

/// `hecate msg -j config`: the config as loaded, includes merged, without runtime overrides
/// (Game Mode's), so the login screen gets your settings and not a temporary state.
fn running_compositor_config() -> Option<Value> {
    std::env::var_os("HECATE_SOCKET")?;
    let out = Command::new(sys::hecate_bin())
        .args(["msg", "-j", "config"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout)
        .ok()
        .filter(Value::is_object)
}

/// The given top-level tables, with nulls dropped (unset options keep hecate's defaults).
pub fn pick(config: &Value, keys: &[&str]) -> Value {
    let mut out = Map::new();
    for key in keys {
        if let Some(v) = config.get(*key)
            && v.is_object()
        {
            out.insert((*key).to_string(), strip_nulls(v.clone()));
        }
    }
    Value::Object(out)
}

fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, strip_nulls(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_tables_and_strips_nulls() {
        let cfg = json!({
            "autostart": [["sh"]],
            "outputs": { "DP-1": { "mode": "1920x1080@60", "scale": null } },
            "keyboard": { "layout": "hu" },
            "binds": { "Mod+T": { "spawn": ["foot"] } }
        });
        let out = pick(&cfg, &["outputs", "keyboard", "autostart"]);
        assert_eq!(
            out,
            json!({ "outputs": { "DP-1": { "mode": "1920x1080@60" } }, "keyboard": { "layout": "hu" } })
        );
    }

    #[test]
    fn takes_accessibility_switches_only() {
        let section = json!({
            "textSize": "larger",
            "strongerContrast": true,
            "delay": 300,
            "command": "rm -rf /",
            "path": "/etc/shadow",
            "nested": { "textSize": "large" },
            "list": [1]
        });
        assert_eq!(
            Value::Object(switches(&section)),
            json!({ "textSize": "larger", "strongerContrast": true, "delay": 300 })
        );
        assert!(switches(&json!("larger")).is_empty());

        let tmp = std::env::temp_dir().join(format!("hg-access-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        assert!(accessibility(&tmp).is_empty());
        fs::write(tmp.join(ACCESSIBILITY_FILE), section.to_string()).unwrap();
        assert_eq!(accessibility(&tmp).len(), 3);
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_profile_survives_the_way_and_is_checked_on_both_ends() {
        let config = json!({
            "profile": { "displayName": "  Cake\u{202e}s\n " , "email": "x" },
            "motion": { "reduced": true },
            "greeter": { "screenOff": 5, "listUsers": false, "share": true }
        });
        let profile = Profile::read(&config);
        assert_eq!(
            profile,
            Profile {
                name: Some("Cakes".into()),
                reduced_motion: true,
                screen: ScreenPrefs {
                    screen_off: Some(30),
                    list_users: Some(false)
                }
            }
        );
        assert_eq!(Profile::read(&profile.write()), profile);
        assert!(!profile.write().to_string().contains("email"));
        for nothing in [
            json!({}),
            json!([]),
            json!({ "profile": 3, "greeter": "no" }),
        ] {
            assert_eq!(Profile::read(&nothing), Profile::default());
        }
        assert_eq!(
            Profile::read(&Profile::default().write()),
            Profile::default()
        );
        let never = ScreenPrefs::read(&json!({ "greeter": { "screenOff": 0 } }));
        assert_eq!(never.screen_off, Some(0));
        assert_eq!(shown_name(&"a".repeat(500)).unwrap().len(), 64);
        assert_eq!(shown_name(" \t\u{200f}"), None);
    }

    #[test]
    fn takes_layout_tables_only() {
        let tmp = std::env::temp_dir().join(format!("hg-fragment-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("compositor.json"),
            json!({
                "outputs": { "DP-1": { "scale": 1.5 } },
                "keyboard": { "layout": "hu" },
                "cursor": "not a table",
                "animations": { "enable": false },
                "background": { "blobs": { "enable": false } },
                "autostart": [["sh"]]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            compositor_fragment(&tmp),
            json!({ "outputs": { "DP-1": { "scale": 1.5 } }, "keyboard": { "layout": "hu" } })
        );
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn prunes_old_snapshots_and_legacy_pictures() {
        let tmp = std::env::temp_dir().join(format!("hg-prune-{}", std::process::id()));
        for d in ["home-1", "home-2", "files", "splash", "other"] {
            fs::create_dir_all(tmp.join(d)).unwrap();
        }
        fs::write(tmp.join("blobs.json"), b"{}").unwrap();
        prune(&tmp, "home-2");
        let mut left: Vec<String> = fs::read_dir(&tmp)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["blobs.json", "home-2", "other"]);
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn session_blobs_must_be_the_users_own_file() {
        let dir = std::env::temp_dir().join(format!("hg-blobs-{}", std::process::id()));
        let elsewhere = std::env::temp_dir().join(format!("hg-blobs-{}.json", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let me = sys::uid();
        assert_eq!(blobs_in(&dir, me), None, "no file yet");

        let state = json!({ "outputs": [{ "output": "DP-1", "blobs": [] }] });
        fs::write(dir.join("blobs.json"), state.to_string()).unwrap();
        assert_eq!(blobs_in(&dir, me), Some(state.clone()));
        assert_eq!(blobs_in(&dir, me + 1), None, "not their directory");

        fs::write(dir.join("blobs.json"), b"{\"outputs\": 3}").unwrap();
        assert_eq!(blobs_in(&dir, me), None, "not what hecate writes");

        fs::remove_file(dir.join("blobs.json")).unwrap();
        fs::write(&elsewhere, state.to_string()).unwrap();
        symlink(&elsewhere, dir.join("blobs.json")).unwrap();
        assert_eq!(blobs_in(&dir, me), None, "a link is never followed");
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_file(&elsewhere).unwrap();
    }
}
