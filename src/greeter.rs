//! The login screen's processes.
//!
//! greetd runs `hecate-greetd session` as the `greeter` user. That starts hecate with a
//! generated config: the system's greeter config (from Nix) plus `user.json`, the keyboard and
//! monitor layout of whoever is selected. hecate draws the background itself, its blobs, and
//! autostarts `hecate-greetd ui`, the supervisor. The supervisor holds greetd's socket and runs
//! the login screen, the native shell's `hecate-shell greeter` (the lock screen's look), over a
//! socket pair ([`crate::link`]): the screen says what the user did, the supervisor makes the
//! greetd requests, strictly one at a time ([`crate::login`]), and gives hecate another user's
//! layout when one is picked.
//!
//! At a login the screen pixelates out until only the blobs are left and asks for the session;
//! once greetd has started it the supervisor remembers the login and tells hecate to exit:
//! hecate leaves that frame up and writes down where its blobs were
//! (`background.blobs.save`), and the session's hecate carries on from there with its first
//! frame. The screen never quits by itself: it goes with the compositor.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::access::{Access, Switches, merged};
use crate::export::{self, ScreenPrefs};
use crate::greetd::{self, Greetd};
use crate::link::{self, Choices, Down, Heard, SessionChoice, Up, UserChoice};
use crate::login::{Login, Out};
use crate::sessions::{self, User};
use crate::sys;

unsafe extern "C" {
    fn umask(mask: u32) -> u32;
}

use crate::log;

/// Where the UI and the supervisor talk (users, sessions, the choice, the result), and the
/// users' home copies. Not the runtime dir itself: hecate reloads its config on any JSON
/// written next to it.
fn ui_dir(runtime: &Path) -> io::Result<PathBuf> {
    let dir = runtime.join("ui");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn runtime() -> io::Result<PathBuf> {
    match std::env::var_os("HECATE_GREETD_RUNTIME") {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => sys::runtime_dir("hecate-greetd"),
    }
}

fn state_file() -> PathBuf {
    sys::state_dir().join("greeter/state.json")
}

fn load_state() -> Value {
    sys::read_json_limited(&state_file(), 1 << 20)
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn save_state(state: &Value) {
    let path = state_file();
    if path.parent().is_some_and(Path::is_dir)
        && let Err(e) = sys::write_json(&path, state, 0o600)
    {
        log(format!("saving {}: {e}", path.display()));
    }
}

/// Remember the login's choice for next time, and that a session ran this boot. `shown` is
/// whether the screen offers this user: next time it opens on the last one it did.
fn remember_login(state: &mut Value, user: &str, session: &str, shown: bool) {
    state["last_user"] = json!(user);
    if shown {
        state["last_shown_user"] = json!(user);
    }
    if !state["sessions"].is_object() {
        state["sessions"] = json!({});
    }
    state["sessions"][user] = json!(session);
    if let Some(boot) = boot_id() {
        state["session_boot_id"] = json!(boot);
    }
    save_state(state);
}

/// Whether the hecate this runs in still answers on its socket.
fn compositor_alive() -> bool {
    std::env::var_os("HECATE_SOCKET")
        .is_some_and(|path| std::os::unix::net::UnixStream::connect(path).is_ok())
}

fn boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Whether a session was started from this login screen since boot: then the one that just
/// ended left its blobs on screen, and the login screen carries on from where they were.
/// After a boot there is nothing to carry on from.
fn after_session(state: &Value) -> bool {
    state["session_boot_id"]
        .as_str()
        .is_some_and(|b| Some(b) == boot_id().as_deref())
}

fn pick_user(users: &[User], runtime: &Path, state: &Value) -> Option<String> {
    let known = |n: &str| users.iter().any(|u| u.name == n);
    let requested = fs::read_to_string(runtime.join("next-user")).ok();
    let _ = fs::remove_file(runtime.join("next-user"));
    requested
        .map(|s| s.trim().to_string())
        .filter(|n| known(n))
        .or_else(|| {
            ["last_user", "last_shown_user"]
                .iter()
                .filter_map(|k| state[*k].as_str())
                .find(|n| known(n))
                .map(String::from)
        })
        .or_else(|| {
            std::env::var("HECATE_GREETD_DEFAULT_USER")
                .ok()
                .filter(|n| known(n))
        })
        .or_else(|| users.first().map(|u| u.name.clone()))
}

fn pick_session(sessions: &[sessions::Session], user: &str, state: &Value) -> Option<String> {
    let known = |id: &str| sessions.iter().any(|s| s.id == id);
    state["sessions"][user]
        .as_str()
        .map(String::from)
        .filter(|id| known(id))
        .or_else(|| {
            std::env::var("HECATE_GREETD_DEFAULT_SESSION")
                .ok()
                .filter(|id| known(id))
        })
        .or_else(|| known("hecate").then(|| "hecate".to_string()))
        .or_else(|| sessions.first().map(|s| s.id.clone()))
}

/// Where the greeter's hecate carries its blobs on from (`background.blobs.resume`). In the
/// UI's directory: hecate reloads its config on any JSON written next to it.
fn resume_file(runtime: &Path) -> PathBuf {
    runtime.join("ui/resume-blobs.json")
}

/// After a session this boot, a copy of where its hecate left the blobs, for the greeter's
/// hecate to start from: the login screen's first frame is then the frame the session left.
/// Otherwise nothing, and the blobs start anew. Returns whether there is something to carry on.
fn prepare_resume(runtime: &Path, state: &Value) -> bool {
    let dest = resume_file(runtime);
    let _ = fs::remove_file(&dest);
    if !after_session(state) {
        return false;
    }
    let blobs = state["last_user"]
        .as_str()
        .and_then(|name| sys::read_passwd().into_iter().find(|p| p.name == name))
        .as_ref()
        .and_then(export::session_blobs);
    match blobs {
        Some(blobs) => sys::write_json(&dest, &blobs, 0o600).is_ok(),
        None => false,
    }
}

/// What the greeter adds to a user's tables: nothing of theirs can take its place. `state` is
/// the copy of their output profiles, which becomes this hecate's output state file; without
/// one the greeter's hecate keeps none.
fn with_own_settings(mut fragment: Value, runtime: &Path, state: Option<&Path>) -> Value {
    fragment["background"] = json!({ "blobs": { "resume": resume_file(runtime) } });
    fragment["output_state"] = match state {
        Some(path) => json!({ "enable": true, "path": path }),
        None => json!({ "enable": false }),
    };
    fragment
}

/// The selected user's output profiles as a file of the greeter's own, named by what is in it
/// (hecate reads its state file again only when the path changes). Older copies go.
fn write_user_profiles(runtime: &Path, file: Option<crate::outputs::StateFile>) -> Option<PathBuf> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let keep = file.and_then(|f| {
        let text = f.to_toml();
        let mut h = DefaultHasher::new();
        text.hash(&mut h);
        let path = runtime.join(format!("outputs-{:016x}.toml", h.finish()));
        // the same copy is kept: hecate notes in it which profile it last used
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            return Some(path);
        }
        match sys::write_atomic(&path, text.as_bytes(), 0o600) {
            Ok(()) => Some(path),
            Err(e) => {
                log(format!("writing {}: {e}", path.display()));
                None
            }
        }
    });
    if let Ok(entries) = fs::read_dir(runtime) {
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("outputs-") && name.ends_with(".toml") && Some(e.path()) != keep {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    keep
}

/// The latest snapshot of a user's export.
fn snapshot_of(user: Option<&str>) -> Option<PathBuf> {
    user.and_then(|name| sys::read_passwd().into_iter().find(|p| p.name == name))
        .as_ref()
        .and_then(export::snapshot)
}

/// The accessibility settings a user shares, or the system has on for everyone.
fn access_of(user: Option<&str>) -> Access {
    let shell = system_settings();
    let system = Access::of_user(
        &system_compositor(),
        shell["accessibility"].as_object().unwrap_or(&Map::new()),
        shell["motion"]["reduced"].as_bool().unwrap_or(false),
    );
    snapshot_of(user)
        .map(|snap| {
            Access::of_user(
                &export::compositor_fragment(&snap),
                &export::accessibility(&snap),
                export::profile(&snap).reduced_motion,
            )
        })
        .unwrap_or_default()
        .or(system)
}

/// What goes over the login screen's own shell settings: the selected user's accessibility
/// section with the list's switches, and when the monitors go off. Nothing locks or suspends
/// here, there is nobody's session to keep.
fn shell_overlay(theirs: Map<String, Value>, access: Access, screen: &Screen) -> Value {
    let mut own = json!({
        "hyprland": { "idle": {
            "lock": 0,
            "suspend": 0,
            "screenOff": screen.off_after,
            "lockedScreenOff": screen.off_after,
        } }
    });
    own["accessibility"] = Value::Object(theirs);
    access.to_shell(&mut own);
    own
}

/// The shell reads its config file again when it changes.
fn write_shell_overlay(ui: &Path, user: Option<&str>, access: Access, screen: &Screen) {
    let theirs = snapshot_of(user)
        .map(|snap| export::accessibility(&snap))
        .unwrap_or_default();
    let overlay = shell_overlay(theirs, access, screen);
    if let Err(e) = sys::write_json(&ui.join(OVERLAY_FILE), &overlay, 0o600)
        .and_then(|()| prepare_home(ui).map(drop))
    {
        log(format!("writing the login screen's settings: {e}"));
    }
}

/// How the login screen itself behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Screen {
    /// Seconds without input before the monitors go off; 0 is never.
    off_after: u32,
    /// Offer the users by name.
    list_users: bool,
}

/// How long the login screen lights an empty room.
const SCREEN_OFF: u32 = 5 * 60;

impl Screen {
    /// `system` is what `shellSettings` says, `user` what the one it opens on set. Users are
    /// only listed if neither says no.
    fn new(system: ScreenPrefs, user: ScreenPrefs) -> Screen {
        Screen {
            off_after: user.screen_off.or(system.screen_off).unwrap_or(SCREEN_OFF),
            list_users: system.list_users != Some(false) && user.list_users != Some(false),
        }
    }

    fn for_user(user: Option<&str>) -> Screen {
        let theirs = snapshot_of(user)
            .map(|snap| export::profile(&snap).screen)
            .unwrap_or_default();
        Screen::new(ScreenPrefs::read(&system_settings()), theirs)
    }
}

/// The selected user's keyboard and monitor layout, checked by `hecate validate` before hecate
/// sees it, with the accessibility list's switches over theirs. Returns whether `user.json`
/// changed.
fn write_user_compositor(runtime: &Path, user: Option<&str>, access: Access) -> bool {
    let snap = snapshot_of(user);
    let fragment = snap
        .as_ref()
        .map(|snap| export::compositor_fragment(snap))
        .unwrap_or_else(|| json!({}));
    let profiles = write_user_profiles(runtime, snap.as_deref().and_then(export::output_profiles));
    let base = system_compositor();
    let finish = |mut fragment: Value| {
        access.to_compositor(&mut fragment, &base);
        with_own_settings(fragment, runtime, profiles.as_deref())
    };
    let path = runtime.join("user.json");
    let old = fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    if old == Some(finish(fragment.clone())) {
        return false;
    }
    let candidate = runtime.join("ui/user.check.json");
    let mut checked = fragment.clone();
    // Nothing to check in an empty fragment (no export, or one with no compositor tables).
    let has_tables = fragment.as_object().is_some_and(|m| !m.is_empty());
    if has_tables && sys::write_json(&candidate, &fragment, 0o600).is_ok() {
        let ok = Command::new(sys::hecate_bin())
            .arg("validate")
            .arg(&candidate)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            log(format!(
                "{}'s compositor settings don't validate, using the defaults",
                user.unwrap_or("?")
            ));
            checked = json!({});
        }
        let _ = fs::remove_file(&candidate);
    }
    let checked = finish(checked);
    if old.as_ref() == Some(&checked) {
        return false;
    }
    if let Err(e) = sys::write_json(&path, &checked, 0o600) {
        log(format!("writing {}: {e}", path.display()));
    }
    true
}

/// `hecate-greetd session`: greetd's `default_session.command`.
pub fn session(extra_args: &[String]) -> io::Result<()> {
    let base = std::env::var("HECATE_GREETD_BASE_CONFIG").map_err(|_| {
        io::Error::other("HECATE_GREETD_BASE_CONFIG is not set (the NixOS module sets it)")
    })?;
    let runtime = sys::runtime_dir("hecate-greetd")?;

    // Start with the layout of whoever the login screen opens on.
    let users = sessions::users();
    let ui = ui_dir(&runtime)?;
    let state = load_state();
    let user = pick_user(&users, &ui, &state);
    let resumed = prepare_resume(&runtime, &state);
    let mut switches = Switches::new(Access::from_state(&state));
    switches.pick(access_of(user.as_deref()));
    write_user_compositor(&runtime, user.as_deref(), switches.now);
    if let Some(u) = &user {
        fs::write(ui.join("next-user"), u)?;
    }

    let config = runtime.join("config.json");
    sys::write_json(&config, &json!({ "include": [base, "user.json"] }), 0o600)?;

    log(format!(
        "starting hecate for the login screen (user {}, blobs carried on from the session: {resumed})",
        user.as_deref().unwrap_or("-")
    ));
    // The session's hecate reads where this one leaves its blobs: whatever greetd's umask is,
    // that file has to be readable by whoever logs in.
    // SAFETY: umask only sets this process's file mode mask and cannot fail.
    unsafe {
        umask(0o022);
    }
    let mut cmd = Command::new(sys::hecate_bin());
    cmd.arg("--config").arg(&config).args(extra_args);
    cmd.env("HECATE_GREETD_RUNTIME", &runtime)
        // No hecate-session.target or activation environment for the greeter user.
        .env("HECATE_NO_SESSION", "1")
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_CURRENT_DESKTOP", "hecate");
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        && let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR")
    {
        let bus = PathBuf::from(rt).join("bus");
        if bus.exists() {
            cmd.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus.display()),
            );
        }
    }
    Err(cmd.exec())
}

struct UiRun<'a> {
    /// The native shell, run as `<shell> greeter`.
    shell: &'a str,
    runtime: &'a Path,
    preview: bool,
    /// Draw on the CPU (tiny-skia): after the screen kept failing, a GPU or driver problem is
    /// the likely cause.
    software: bool,
}

/// How a run of the login screen ended.
struct UiEnd {
    status: io::Result<ExitStatus>,
    /// greetd started this user's session.
    launched: Option<(String, String)>,
}

/// [`shell_overlay`], kept in the UI's directory.
const OVERLAY_FILE: &str = "shell-overlay.json";

/// The NixOS module's `shellSettings`.
fn system_settings() -> Value {
    std::env::var_os("HECATE_GREETD_SHELL_CONFIG")
        .and_then(|path| sys::read_json_limited(Path::new(&path), 1 << 20))
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// The NixOS module's `settings`, which `user.json` goes over.
fn system_compositor() -> Value {
    std::env::var_os("HECATE_GREETD_BASE_CONFIG")
        .and_then(|path| sys::read_json_limited(Path::new(&path), 1 << 20))
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// The shell's home for the login screen: the same for every user, so nothing of theirs is in
/// it. Its settings are the shell's defaults, or `HECATE_GREETD_SHELL_CONFIG` (the NixOS
/// module's `shellSettings`), with [`shell_overlay`] on top.
fn prepare_home(runtime: &Path) -> io::Result<PathBuf> {
    let home = runtime.join("home");
    let config_dir = home.join(".config/illogical-impulse");
    fs::create_dir_all(&config_dir)?;
    let overlay = sys::read_json_limited(&runtime.join(OVERLAY_FILE), 64 << 10)
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let settings = merged(system_settings(), overlay);
    sys::write_json(&config_dir.join("config.json"), &settings, 0o600)?;
    for d in [".local/state", ".cache", ".local/share"] {
        fs::create_dir_all(home.join(d))?;
    }
    Ok(home)
}

/// Start `<shell> greeter` with its end of the link as fd [`link::CHILD_FD`].
fn spawn_ui(run: &UiRun) -> io::Result<(Child, UnixStream)> {
    let home = prepare_home(run.runtime)?;
    let (ours, theirs) = UnixStream::pair()?;
    let mut cmd = Command::new(run.shell);
    cmd.arg("greeter");
    cmd.env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env(link::FD_ENV, link::CHILD_FD.to_string())
        // Nothing but the greeter's own config and panel.
        .env_remove("HECATE_SHELL_CONFIG")
        .env_remove("HECATE_SHELL_PANELS")
        .env_remove("HECATE_SHELL_SOCKET")
        // greetd's socket is the supervisor's alone: the screen has the link.
        .env_remove("GREETD_SOCK");
    if run.preview {
        cmd.env("HECATE_GREETD_PREVIEW", "1");
    } else {
        cmd.env_remove("HECATE_GREETD_PREVIEW");
    }
    if run.software {
        cmd.env("ICED_BACKEND", "tiny-skia");
    }
    // Its own process group, so nothing it started outlives it.
    cmd.process_group(0);
    let fd = theirs.as_raw_fd();
    // SAFETY: the hook only calls prctl, dup2 and fcntl, which are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            sys::die_with_parent()?;
            sys::hand_fd(fd, link::CHILD_FD)
        });
    }
    let child = cmd.spawn()?;
    drop(theirs);
    Ok((child, ours))
}

/// Run the login screen once: give it `choices`, do the greetd requests it asks for through
/// `login`, and say what greetd answered. `on_change` hears of another user being picked and of
/// the accessibility list being changed, and says what the list is to show then;
/// `on_launch`, once, of greetd having started a session, while the screen still runs: the
/// screen never quits for a login, hecate exiting takes it down.
fn run_ui<G: Greetd>(
    run: &UiRun,
    login: &mut Login<G>,
    choices: Choices,
    sessions: &[sessions::Session],
    mut on_change: impl FnMut(&Up) -> Option<Access>,
    mut on_launch: impl FnMut(&str, &str),
) -> io::Result<UiEnd> {
    let (mut child, mut stream) = spawn_ui(run)?;
    let pgid = child.id();
    let (tx, rx) = mpsc::channel();
    let reader = stream.try_clone()?;
    std::thread::spawn(move || link::read(reader, tx));
    if let Err(e) = link::send(&mut stream, &Down::Choices(choices)) {
        log(format!("the login screen didn't take its choices: {e}"));
    }
    let mut launched: Option<((String, String), Instant)> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(e),
        }
        if let Some((_, at)) = &launched
            && at.elapsed() > HANDOVER_GRACE
        {
            // hecate was told to exit and the screen is still here: it has no reason to stay.
            sys::kill_group(pgid, sys::SIGTERM);
        }
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(Heard::Up(up)) => {
                if matches!(up, Up::Select { .. } | Up::Access(_)) {
                    if let Some(access) = on_change(&up)
                        && let Err(e) = link::send(&mut stream, &Down::Access(access))
                    {
                        log(format!("telling the login screen: {e}"));
                    }
                    continue;
                }
                for out in login.handle(up, sessions) {
                    match out {
                        Out::Say(down) => {
                            if let Err(e) = link::send(&mut stream, &down) {
                                log(format!("telling the login screen: {e}"));
                            }
                        }
                        Out::Launched { user, session } => {
                            on_launch(&user, &session);
                            if run.preview {
                                sys::kill_group(pgid, sys::SIGTERM);
                            }
                            launched = Some(((user, session), Instant::now()));
                        }
                    }
                }
            }
            Ok(Heard::Closed) => {
                if launched.is_none() {
                    // It let go of the link: it can't log anyone in any more.
                    log("the login screen closed its link");
                    sys::kill_group(pgid, sys::SIGTERM);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    // Whatever it started goes with it, but the handover to the session doesn't wait on
    // stragglers that aren't there.
    sys::kill_group(pgid, sys::SIGTERM);
    let deadline = Instant::now() + Duration::from_millis(100);
    while sys::group_alive(pgid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    sys::kill_group(pgid, sys::SIGKILL);
    Ok(UiEnd {
        status,
        launched: launched.map(|(l, _)| l),
    })
}

/// How long the screen may outlive a login before it is stopped (hecate takes it down at
/// once; greetd SIGTERMs the greeter 5 s after the session started).
const HANDOVER_GRACE: Duration = Duration::from_secs(3);

/// What the screen starts with. Without a user list it isn't told a single name, nor what
/// anyone logged into last.
fn choices(
    users: &[User],
    sessions: &[sessions::Session],
    user: Option<&str>,
    state: &Value,
    screen: &Screen,
    access: Access,
) -> Choices {
    let shown: &[User] = if screen.list_users { users } else { &[] };
    let user = user.filter(|_| screen.list_users);
    Choices {
        users: shown
            .iter()
            .map(|u| UserChoice {
                name: u.name.clone(),
                display_name: u.display_name.clone(),
                picture: u.avatar.clone(),
            })
            .collect(),
        list_users: screen.list_users,
        sessions: sessions
            .iter()
            .map(|s| SessionChoice {
                id: s.id.clone(),
                name: s.name.clone(),
            })
            .collect(),
        user: user.map(String::from),
        session: pick_session(sessions, user.unwrap_or_default(), state),
        // What each user logged into last, for when the screen switches to them.
        last_sessions: shown
            .iter()
            .filter_map(|u| Some((u.name.clone(), pick_session(sessions, &u.name, state)?)))
            .collect(),
        access,
    }
}

/// `hecate msg <args>` to the hecate this runs in.
fn hecate_msg(args: &[&str]) {
    let _ = Command::new(sys::hecate_bin())
        .arg("msg")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// `hecate-greetd ui`: run inside the greeter's hecate. Holds greetd's socket for as long as
/// the greeter runs, so a login screen that crashes and is started again finds its greetd
/// connection as it was (its open session cancelled).
pub fn ui() -> io::Result<()> {
    let runtime = runtime()?;
    let ui = ui_dir(&runtime)?;
    let shell = sys::shell_bin();
    let in_compositor = std::env::var_os("HECATE_SOCKET").is_some();
    let mut login = Login::new(greetd::Client::from_env()?);

    // Shared by the two things that change it while the screen is up.
    let state = RefCell::new(load_state());
    let mut failures = 0u32;
    let mut user: Option<String> = None;
    let mut switches = Switches::new(Access::from_state(&state.borrow()));
    loop {
        let mut users = sessions::users();
        sessions::copy_avatars(&mut users, &ui);
        let sessions = sessions::sessions();
        if user
            .as_ref()
            .is_none_or(|u| !users.iter().any(|x| &x.name == u))
        {
            user = pick_user(&users, &ui, &state.borrow());
            switches.pick(access_of(user.as_deref()));
        }
        let screen = Screen::for_user(user.as_deref());

        write_shell_overlay(&ui, user.as_deref(), switches.now, &screen);
        if write_user_compositor(&runtime, user.as_deref(), switches.now) && in_compositor {
            // Apply the layout before the screen maps its surfaces.
            hecate_msg(&["reload"]);
        }

        let software = failures >= 3;
        if software {
            log("the login screen keeps failing: drawing it on the CPU");
        }
        let started = Instant::now();
        let choices = choices(
            &users,
            &sessions,
            user.as_deref(),
            &state.borrow(),
            &screen,
            switches.now,
        );
        let shown: Vec<String> = choices.users.iter().map(|u| u.name.clone()).collect();
        login.show(shown.iter().cloned());
        let end = run_ui(
            &UiRun {
                shell: &shell,
                runtime: &ui,
                preview: false,
                software,
            },
            &mut login,
            choices,
            &sessions,
            |change| {
                match change {
                    // Their keyboard and monitors, while the screen stays up.
                    Up::Select { user: name } => {
                        let known = screen.list_users && users.iter().any(|u| &u.name == name);
                        if user.as_ref() == Some(name) || !known {
                            return None;
                        }
                        user = Some(name.clone());
                        switches.pick(access_of(Some(name)));
                    }
                    Up::Access(wanted) => {
                        let mut state = state.borrow_mut();
                        state["accessibility"] = json!(switches.change(*wanted));
                        save_state(&state);
                    }
                    _ => return None,
                }
                write_shell_overlay(&ui, user.as_deref(), switches.now, &screen);
                if write_user_compositor(&runtime, user.as_deref(), switches.now) && in_compositor {
                    hecate_msg(&["reload"]);
                }
                Some(switches.now)
            },
            |who, what| {
                // greetd has the session and starts it once hecate is gone. Remember the
                // login first: this process goes down with hecate too, or soon after.
                remember_login(
                    &mut state.borrow_mut(),
                    who,
                    what,
                    shown.iter().any(|u| u == who),
                );
                log(format!(
                    "logging in after {:.1} s, telling hecate to exit",
                    started.elapsed().as_secs_f64()
                ));
                if in_compositor {
                    hecate_msg(&["exit"]);
                }
            },
        );
        let (status, launched) = match end {
            Ok(end) => (end.status, end.launched.is_some()),
            Err(e) => (Err(e), false),
        };
        let code = status.as_ref().ok().and_then(ExitStatus::code);
        // A login: greetd took the session (any exit status after that).
        let launched = launched || login.launched();
        log(format!(
            "the login screen ended ({code:?}, launched: {launched}) after {:.1} s",
            started.elapsed().as_secs_f64()
        ));
        if launched {
            break;
        }
        // Its conversation went with it.
        login.reset();
        if in_compositor && !compositor_alive() {
            log("the compositor is gone, stopping");
            return Ok(());
        }
        log(format!(
            "the login screen exited ({code:?}, {:?}); starting it again",
            status.err()
        ));
        if started.elapsed() < Duration::from_secs(20) {
            failures += 1;
        } else {
            failures = 0;
        }
        if failures >= 6 {
            return Err(io::Error::other("the login screen keeps failing"));
        }
        std::thread::sleep(Duration::from_millis(500 * failures as u64));
    }

    // Normally done at the login and hecate is gone (the message fails at once); this is for
    // a message that didn't get through.
    if in_compositor {
        hecate_msg(&["exit"]);
    }
    Ok(())
}

/// `hecate-greetd preview`: the login screen over your session, as it is at login. Nothing
/// logs in: any answer "succeeds" and the screen pixelates away. Escape closes it.
pub fn preview() -> io::Result<()> {
    if let Err(e) = export::sync() {
        log(format!("sync: {e}"));
    }
    let me = sys::current_user()?;
    let runtime = sys::runtime_dir("hecate-greetd-preview")?;
    let mut users = vec![sessions::user_entry(&me)];
    sessions::copy_avatars(&mut users, &runtime);
    let screen = Screen::for_user(Some(&me.name));
    let mut switches = Switches::default();
    switches.pick(access_of(Some(&me.name)));
    write_shell_overlay(&runtime, Some(&me.name), switches.now, &screen);
    let sessions = sessions::sessions();
    let mut login = Login::new(greetd::Pretend);
    login.show([me.name.as_str()]);
    run_ui(
        &UiRun {
            shell: &sys::shell_bin(),
            runtime: &runtime,
            preview: true,
            software: false,
        },
        &mut login,
        choices(
            &users,
            &sessions,
            Some(&me.name),
            &json!({}),
            &screen,
            switches.now,
        ),
        &sessions,
        |change| {
            // Only the shell's half shows here: this hecate is your session's.
            if let Up::Access(wanted) = change {
                switches.change(*wanted);
                write_shell_overlay(&runtime, Some(&me.name), switches.now, &screen);
            }
            None
        },
        |_, _| {},
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blobs_carry_on_only_after_a_session_this_boot() {
        assert!(!after_session(&json!({})));
        assert!(!after_session(
            &json!({ "session_boot_id": "not this boot" })
        ));
        if let Some(boot) = boot_id() {
            assert!(after_session(&json!({ "session_boot_id": boot })));
        }
        let runtime = std::env::temp_dir().join(format!("hg-resume-{}", std::process::id()));
        fs::create_dir_all(runtime.join("ui")).unwrap();
        fs::write(resume_file(&runtime), b"{}").unwrap();
        assert!(!prepare_resume(&runtime, &json!({ "last_user": "root" })));
        assert!(!resume_file(&runtime).exists(), "a stale copy is gone");
        fs::remove_dir_all(&runtime).unwrap();
    }

    const SCREEN: Screen = Screen {
        off_after: 300,
        list_users: true,
    };

    #[test]
    fn the_users_accessibility_goes_over_the_screens_own_settings() {
        let base = json!({ "accessibility": { "textSize": "large", "other": 1 }, "bar": {}, "hyprland": { "idle": { "lock": 60 }, "x": 1 } });
        let theirs = json!({ "textSize": "larger", "theirs": 2 });
        let access = Access::of_user(&json!({}), theirs.as_object().unwrap(), false);
        assert_eq!(
            merged(
                base,
                shell_overlay(theirs.as_object().unwrap().clone(), access, &SCREEN)
            ),
            json!({
                "accessibility": { "textSize": "larger", "strongerContrast": false, "other": 1, "theirs": 2 },
                "motion": { "reduced": false },
                "bar": {},
                "hyprland": {
                    "idle": { "lock": 0, "suspend": 0, "screenOff": 300, "lockedScreenOff": 300 },
                    "x": 1
                }
            })
        );
    }

    #[test]
    fn the_screens_own_settings_come_from_the_system_and_the_user() {
        let prefs = |screen_off, list_users| ScreenPrefs {
            screen_off,
            list_users,
        };
        let none = prefs(None, None);
        assert_eq!(Screen::new(none, none), SCREEN);
        assert_eq!(
            Screen::new(prefs(Some(60), None), prefs(Some(0), None)).off_after,
            0,
            "the user's time wins, never included"
        );
        assert_eq!(Screen::new(prefs(Some(60), None), none).off_after, 60);
        // Either can take the list away, neither can give it back.
        for (system, user, list) in [
            (Some(true), Some(false), false),
            (Some(false), Some(true), false),
            (Some(true), None, true),
        ] {
            assert_eq!(
                Screen::new(prefs(None, system), prefs(None, user)).list_users,
                list
            );
        }
    }

    fn user(name: &str) -> User {
        User {
            name: name.into(),
            display_name: name.to_uppercase(),
            uid: 1000,
            avatar: Some(format!("/run/ui/{name}")),
            shared: true,
        }
    }

    fn hecate_session(id: &str) -> sessions::Session {
        sessions::Session {
            id: id.into(),
            name: id.into(),
            comment: String::new(),
            exec: vec![id.into()],
            desktop_names: vec![],
        }
    }

    #[test]
    fn without_a_user_list_the_screen_is_told_no_names() {
        let users = [user("cakes"), user("guest")];
        let sessions = [hecate_session("plasma"), hecate_session("hecate")];
        let state = json!({ "last_user": "cakes", "sessions": { "cakes": "plasma" } });
        let of = |list_users| {
            choices(
                &users,
                &sessions,
                Some("cakes"),
                &state,
                &Screen {
                    list_users,
                    ..SCREEN
                },
                Access::default(),
            )
        };
        let listed = of(true);
        assert_eq!(listed.users.len(), 2);
        assert_eq!(listed.user.as_deref(), Some("cakes"));
        assert_eq!(listed.session.as_deref(), Some("plasma"));
        assert_eq!(listed.users[0].picture.as_deref(), Some("/run/ui/cakes"));

        let hidden = of(false);
        assert!(!hidden.list_users);
        assert_eq!(hidden.session.as_deref(), Some("hecate"));
        let said = serde_json::to_string(&hidden).unwrap();
        assert!(!said.contains("cakes") && !said.contains("guest"), "{said}");
    }

    #[test]
    fn the_screen_opens_on_the_last_user_it_shows() {
        let dir = std::env::temp_dir().join(format!("hg-pick-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let users = [user("cakes"), user("guest")];
        let mut state = json!({});
        remember_login(&mut state, "guest", "hecate", true);
        assert_eq!(pick_user(&users, &dir, &state).as_deref(), Some("guest"));
        // Somebody it doesn't list logged in after that.
        remember_login(&mut state, "admin", "hecate", false);
        assert_eq!(state["last_user"], "admin", "whose blobs are on screen");
        assert_eq!(pick_user(&users, &dir, &state).as_deref(), Some("guest"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_user_cannot_replace_the_greeters_own_settings() {
        let runtime = Path::new("/run/user/1/hecate-greetd");
        let theirs = json!({
            "keyboard": { "layout": "hu" },
            "background": { "blobs": { "enable": false, "resume": "/etc/passwd" } },
            "output_state": { "path": "/etc/shadow" }
        });
        assert_eq!(
            with_own_settings(theirs.clone(), runtime, None),
            json!({
                "keyboard": { "layout": "hu" },
                "background": { "blobs": { "resume": "/run/user/1/hecate-greetd/ui/resume-blobs.json" } },
                "output_state": { "enable": false }
            })
        );
        let copy = runtime.join("outputs-00.toml");
        assert_eq!(
            with_own_settings(theirs, runtime, Some(&copy))["output_state"],
            json!({ "enable": true, "path": "/run/user/1/hecate-greetd/outputs-00.toml" })
        );
    }

    #[test]
    fn the_users_profiles_become_a_copy_of_the_greeters_own() {
        let runtime = std::env::temp_dir().join(format!("hg-profiles-{}", std::process::id()));
        fs::create_dir_all(&runtime).unwrap();
        let file = crate::outputs::StateFile::parse(
            "[[profile]]\nmonitors = [\"LG OLED55 \"]\n[profile.outputs.\"LG OLED55 \"]\nscale = 2.0\n",
        );
        let a = write_user_profiles(&runtime, file.clone()).unwrap();
        assert!(a.starts_with(&runtime));
        let text = fs::read_to_string(&a).unwrap();
        assert!(text.contains("scale = 2.0"), "{text}");
        // hecate writes into its copy; the same profiles keep that copy
        fs::write(&a, format!("{text}\n# touched\n")).unwrap();
        assert_eq!(write_user_profiles(&runtime, file.clone()), Some(a.clone()));
        assert!(fs::read_to_string(&a).unwrap().contains("touched"));
        // another user's (or none): the old copy goes
        let other = crate::outputs::StateFile::parse("[[profile]]\nmonitors = [\"x\"]\n");
        let b = write_user_profiles(&runtime, other).unwrap();
        assert_ne!(a, b);
        assert!(!a.exists());
        assert_eq!(write_user_profiles(&runtime, None), None);
        assert!(!b.exists());
        fs::remove_dir_all(&runtime).unwrap();
    }

    /// A stand-in for `hecate-shell greeter` that logs in through the link, then stays.
    const FAKE_SCREEN: &str = r#"#!/bin/sh
[ "$1" = greeter ] || exit 9
[ "$HECATE_GREETD_FD" = 3 ] || exit 8
printf '%s\n' "${GREETD_SOCK-unset}" > "$HOME/greetd-sock"
read -r choices <&3
printf '%s\n' "$choices" > "$HOME/choices"
echo '{"type":"select","user":"guest"}' >&3
read -r access <&3
printf '%s\n' "$access" > "$HOME/access"
echo '{"type":"access","zoom":true,"color_filter":"grey"}' >&3
echo '{"type":"start","id":1,"user":"cakes"}' >&3
read -r prompt <&3
printf '%s\n' "$prompt" > "$HOME/prompt"
echo '{"type":"answer","id":1,"text":"pw"}' >&3
read -r ok <&3
printf '%s\n' "$ok" > "$HOME/ok"
echo '{"type":"launch","id":1,"session":"hecate"}' >&3
exec sleep 30
"#;

    #[test]
    fn the_screen_logs_in_through_the_link_and_is_stopped_after_the_handover() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("hg-run-ui-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let shell = dir.join("fake-shell");
        fs::write(&shell, FAKE_SCREEN).unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
        let sessions = vec![sessions::Session {
            id: "hecate".into(),
            name: "hecate".into(),
            comment: String::new(),
            exec: vec!["hecate".into()],
            desktop_names: vec![],
        }];
        let users = vec![User {
            name: "cakes".into(),
            display_name: "Cakes".into(),
            uid: 1000,
            avatar: None,
            shared: false,
        }];
        // As under greetd, which gives its greeter the socket: only this process's.
        // SAFETY: no other test in this crate reads or writes this variable.
        unsafe { std::env::set_var("GREETD_SOCK", "/run/greetd-test.sock") };
        let mut login = Login::new(greetd::Pretend);
        login.show(["cakes"]);
        let mut changes = Vec::new();
        let mut launches = Vec::new();
        let started = Instant::now();
        let end = run_ui(
            &UiRun {
                shell: shell.to_str().unwrap(),
                runtime: &dir,
                preview: false,
                software: false,
            },
            &mut login,
            choices(
                &users,
                &sessions,
                Some("cakes"),
                &json!({}),
                &SCREEN,
                Access::default(),
            ),
            &sessions,
            |up| {
                changes.push(up.clone());
                matches!(up, Up::Select { .. }).then(|| Access {
                    sticky_keys: true,
                    ..Access::default()
                })
            },
            |u, s| launches.push((u.to_owned(), s.to_owned())),
        )
        .unwrap();
        assert_eq!(
            changes,
            [
                Up::Select {
                    user: "guest".into()
                },
                Up::Access(Access {
                    zoom: true,
                    color_filter: crate::access::Filter::Grey,
                    ..Access::default()
                })
            ]
        );
        assert_eq!(launches, [("cakes".to_owned(), "hecate".to_owned())]);
        assert_eq!(end.launched, Some(("cakes".into(), "hecate".into())));
        assert!(login.launched());
        // It stayed up after the launch until the supervisor stopped it.
        let took = started.elapsed();
        assert!(
            took >= HANDOVER_GRACE && took < Duration::from_secs(10),
            "{took:?}"
        );
        let home = dir.join("home");
        assert_eq!(
            fs::read_to_string(home.join("greetd-sock")).unwrap(),
            "unset\n"
        );
        let choices: Value =
            serde_json::from_str(&fs::read_to_string(home.join("choices")).unwrap()).unwrap();
        assert_eq!(choices["type"], "choices");
        assert_eq!(choices["users"][0]["display_name"], "Cakes");
        assert_eq!(choices["access"]["text_size"], "normal");
        let access: Value =
            serde_json::from_str(&fs::read_to_string(home.join("access")).unwrap()).unwrap();
        assert_eq!(access["type"], "access");
        assert_eq!(access["sticky_keys"], true);
        let prompt: Value =
            serde_json::from_str(&fs::read_to_string(home.join("prompt")).unwrap()).unwrap();
        assert_eq!(
            prompt,
            json!({ "type": "prompt", "id": 1, "text": "Password:", "secret": true })
        );
        let ok: Value =
            serde_json::from_str(&fs::read_to_string(home.join("ok")).unwrap()).unwrap();
        assert_eq!(ok, json!({ "type": "success", "id": 1 }));
        fs::remove_dir_all(&dir).unwrap();
    }
}
