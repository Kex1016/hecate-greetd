<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/hecate-greetd-lockup-dark.svg">
    <img alt="hecate-greetd" src="assets/logo/hecate-greetd-lockup-light.svg" width="681">
  </picture>
</h1>

A [greetd](https://sr.ht/~kennylevinsen/greetd/) greeter for
[hecate](https://github.com/Kex1016/hecate). The login screen is the native hecate shell's lock
screen on greetd (`hecate-shell greeter`), running inside hecate on the same animated blob
background as the desktop. No QuickShell, no Qt.

- **Always the blobs.** The greeter draws no wallpaper and no colours of its own. hecate's
  blob background shows for every user, always moving. The NixOS module forces
  `background.blobs` on (and `splash` off), whatever `settings` says.
- **One look for everyone.** The screen is the lock screen's: the clock, the `login: host`
  window with the user chips, the prompt, the session chips and key hints, the failure window,
  and a strip with the keyboard layout, the battery and sleep / reboot / shutdown (no password
  needed: nobody is logged in). Of the selected user it takes their picture, the name their
  shell shows them by and their accessibility settings; no wallpaper, colours or other shell
  config.
- **The selected user's monitors and input.** Their hecate `outputs` (mode, refresh rate,
  scale, orientation, position, VRR), keyboard, input and cursor settings are merged into the
  greeter's compositor config the moment they are picked. hecate hot-plugs them, so a monitor
  plugged in later gets that user's layout. Picking another user never restarts the UI.
- **For whoever can't see or type well.** An accessibility list bottom left: screen zoom, larger
  text, stronger contrast, reduced motion, sticky, slow and mouse keys, a colour filter. What is
  switched on there stays on for this screen; a user's own settings come along when they are
  picked. The zoom's keys (`Mod+Alt+8`, `Mod+Alt+=`, `Mod+Alt+-`, `Mod+Alt` and the wheel) work
  without it.
- **By name too.** `other…` asks for a user name. A name nobody has and a wrong password get the
  same answer after the same wait, and a typed name is never written to the log.
- **Expired passwords are changed on the way in.** greetd up to 0.10.3 refuses them; the module
  carries greetd's own fix until there is a release with it.
- **Configured from the shell.** Settings → hecate-greetd (next to hecate): sharing on or off,
  the monitor layout and input the login screen takes, when it turns the monitors off
  (5 minutes), whether it lists users, and Sync now and Preview.

## How it fits together

```
greetd ── hecate-greetd session            (as the `greeter` user)
            └─ hecate --config $XDG_RUNTIME_DIR/hecate-greetd/config.json
                 include = [ <greeter config from Nix>, "user.json" ]   ← selected user's
                 └─ autostart: hecate-greetd ui                          outputs/keyboard/...
                      │  holds greetd's socket (GREETD_SOCK)
                      └─ hecate-shell greeter     the screen, on the session lock
                           ↕ a socket pair (fd 3): the screen says what the user did,
                             the supervisor makes the greetd requests and says what greetd
                             answered
                           another user picked: apply their layout, reload hecate
                           greetd started the session: remember the login, then
                           `hecate msg exit` while the blobs are still on screen
```

The screen never talks to greetd. The supervisor makes every request itself and reads its
response before the next one goes out (greetd answers each request once, in order), so the
`success` of a cancel can never be taken for a new session's. Each conversation has an id, and
anything for an id that isn't the one in flight is dropped on both sides: a late answer can't
reach the next user's session. The supervisor keeps the greetd connection when the screen
crashes; it cancels the session the screen left open and starts the screen again.

The greeter can't read home directories, so the user's shell shares what it needs:
`hecate-greetd sync` (run by the shell at startup and after any relevant change) copies the
compositor tables the login screen takes (`outputs`, `keyboard`, `input`, `cursor`) from the
running hecate, their picture, their name and what they set for the login screen itself into
`/var/lib/hecate-greetd/users/<user>/`, which the user owns and the
`greeter` group reads. Snapshots are swapped atomically, and old copies of wallpapers, colours
and splash pictures are pruned. Nothing else of the user's leaves their home.

The greeter treats an export as untrusted: it checks the owner, never follows symlinks, caps
sizes, takes only those compositor tables (no autostart, binds or environment), validates them
with `hecate validate`, works on a private copy and kills everything a UI instance started when
it exits.

### The blobs carry over the login

- **Login.** When greetd has authenticated the user, the screen pixelates out and lifts its
  veil so only the blobs are on screen, then asks for the session. The greeter's hecate then exits and writes its blob simulations to
  `/run/hecate-greetd/blobs.json` (`background.blobs.save`). The session's hecate resumes from
  that file (`background.blobs.resume`), so its first frame is the next blob frame.
- **Logout.** A session whose hecate saves its blobs to
  `/var/lib/hecate-greetd/users/<user>/blobs.json` leaves them there, and the greeter's hecate
  carries on from them. The greeter reads that file only if a session has run since boot and the
  file is the user's own and looks like hecate's.
- **No splash.** With the blob background on, hecate draws no login splash: no picture is
  decoded or held, and the first frame doesn't wait for the shell.

### The first frame does not go black

The session takes over the monitors with a page flip rather than a modeset: hecate reads what
the CRTC shows when it takes the output over (format, modifier, VRR) and keeps VRR on for its
first commit, so the refresh timing doesn't change at login. Gamma is not reset when no table is
set. The journal says what happened, once per output:

```
first frame on DP-1 committed in 9 ms (flipped onto the mode already on screen, no modeset)
first frame on DP-1 kept what was on screen: AB30 0x…, VRR on
```

Check it after a login with `journalctl -b -t hecate | grep 'first frame'`. If a frame still goes
black, `sudo hecate-handover-capture`, then log out and in: the capture (planes before and
after, both journals, every atomic commit the kernel saw in between) is written to
`/var/log/hecate-handover-capture.log`. It needs a kernel with the DRM debug switch and turns
its output off again after the first frame or five minutes.

Between the login screen and the session the GPU stays open (`hecate-greetd-hold-gpu`), so the
kernel doesn't put the text console back. greetd switches tty1 to text mode before each session,
so `services.hecate-greetd.hideConsole` (on by default) keeps the console off tty1
(`fbcon=vc:2-63`); boot messages and the emergency shell go to tty2 (Ctrl+Alt+F2).

Two behaviours worth knowing:

- An account without a password is not logged in by being selected: nothing is asked of greetd
  until Enter, as on the lock screen. Enter opens the conversation with what was typed, which
  answers the first secret prompt. A fingerprint reader in greetd's PAM stack therefore starts
  on Enter too.
- Tab and Shift+Tab pick the user, Ctrl+S and Ctrl+Shift+S the session; the chips take a
  click. Switching user cancels the conversation in flight.

If the screen fails to start three times in a row, it is started again drawing on the CPU
(`ICED_BACKEND=tiny-skia`), for a GPU or driver that won't come up.

## NixOS

```nix
# flake.nix
inputs.hecate-greetd = {
  url = "github:Kex1016/hecate-greetd";
  inputs.hecate.follows = "hecate";   # the same hecate and shell your users run
};

# configuration.nix
imports = [ inputs.hecate.nixosModules.default inputs.hecate-greetd.nixosModules.default ];
programs.hecate.enable = true;
services.hecate-greetd.enable = true;   # turn SDDM / GDM off
```

Options (`services.hecate-greetd.*`):

| option | default | |
| --- | --- | --- |
| `users` | every `isNormalUser` | accounts offered, in order; each gets its export directory |
| `defaultUser` | first user | selected on the first start; after that the last to log in |
| `defaultSession` | `services.displayManager.defaultSession` | else `hecate` |
| `settings` | `{ }` | hecate config for the greeter's compositor, under each user's outputs, keyboard, input and cursor. The background is not set here: it is always the blobs |
| `shellSettings` | `{ }` | settings of the shell for the login screen, e.g. `{ time.format = "h:mm AP"; }`. `greeter.screenOff` (seconds, 0 for never) and `accessibility` count until a user sets their own; `greeter.listUsers = false` hides the user list whatever they set |
| `fonts` | the haiiro set from the hecate flake | installed system-wide with their fontconfig file, so the fallback order holds for every program. IBM VGA 8x16, Jacquard 24, GNU Unifont as fallback |
| `hideConsole` | `true` | keeps the text console off tty1 (see above) |
| `extraPackages` | `[ ]` | packages the login screen needs, installed system-wide. Add the cursor theme your `settings.cursor` names |
| `hecatePackage`, `shellPackage` | `programs.hecate.package`, the flake's `hecate-shell-native` | |

Give the greeter the haiiro pixel cursor before anyone has synced:

```nix
services.hecate-greetd = {
  extraPackages = [ /* the haiiro cursor package */ ];
  settings.cursor = { theme = "haiiro"; size = 24; };
};
```

`services.displayManager.autoLogin` maps to greetd's `initial_session` (straight into hecate).
The PAM stack is greetd's (the system `login` stack); the gnome-keyring is unlocked with the
login password. When an expired password is changed at login the keyring keeps the old one, because
it can't be reached before the session starts: from the next login on, apps ask for that one.

The module also puts `hecate-handover-capture` on the system path (see above) and creates
`/run/hecate-greetd` for the greeter's blob file.

## Commands

```
hecate-greetd session         greetd's default_session command
hecate-greetd ui              the login screen, autostarted by the greeter's hecate
hecate-greetd sync [--json]   share your monitors and input with the login screen (the shell runs it)
hecate-greetd preview         the login screen in your session; Escape closes it
hecate-greetd users | sessions   what the login screen offers, as JSON
```

## Development

`cargo test` runs the supervisor's tests, the login against a fake greetd among them; the
screen's are in hecate (`crates/hecate-shell/src/panels/lock/greeter`). `nix build
.#hecate-greetd --override-input hecate path:../hecate` builds against a local hecate
checkout, and `hecate-greetd preview` (from a hecate session) shows the greeter without logging
out: any answer "logs in", and Escape closes it.

License: GPL-3.0-or-later, like hecate and the shell it runs.
