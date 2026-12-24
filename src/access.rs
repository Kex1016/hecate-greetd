//! The login screen's accessibility list: what somebody needs to be able to log in at all.
//!
//! What is switched on there stays on for this screen, whoever logs in and across restarts
//! (the greeter's state file). When a user is picked, their own settings come on top: a switch
//! is on if either has it on. A change made on the screen holds until another user is picked,
//! also over what that user has.
//!
//! Two programs carry it out, each with its own config: hecate (zoom, colour filter, the key
//! helpers) and the shell (text size, contrast, motion). [`Access::to_compositor`] and
//! [`Access::to_shell`] write the keys; everything else in those tables stays as the user has it
//! (the zoom's level, how long slow keys wait).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSize {
    #[default]
    Normal,
    Large,
    Larger,
}

/// hecate's `accessibility.color_filter.kind`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Filter {
    #[default]
    None,
    Protanopia,
    Deuteranopia,
    Tritanopia,
    Grey,
    Inverted,
}

/// The list, as the screen shows it. Everything is off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Access {
    pub zoom: bool,
    pub text_size: TextSize,
    pub stronger_contrast: bool,
    pub reduced_motion: bool,
    pub sticky_keys: bool,
    pub slow_keys: bool,
    pub mouse_keys: bool,
    pub color_filter: Filter,
}

/// A value the way `T` is written, or its default.
fn read<T: Default + serde::de::DeserializeOwned>(v: Option<&Value>) -> T {
    v.and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

type Field = fn(&mut Access) -> &mut bool;

/// hecate's switches: the table under `accessibility` and where it is on this list.
const SWITCHES: [(&str, Field); 4] = [
    ("zoom", |a| &mut a.zoom),
    ("sticky_keys", |a| &mut a.sticky_keys),
    ("slow_keys", |a| &mut a.slow_keys),
    ("mouse_keys", |a| &mut a.mouse_keys),
];

impl Access {
    /// What a user shares: their compositor tables, the shell's `accessibility` section and
    /// whether their shell cuts its transitions.
    pub fn of_user(compositor: &Value, shell: &Map<String, Value>, reduced_motion: bool) -> Access {
        let theirs = &compositor["accessibility"];
        let mut out = Access {
            text_size: read(shell.get("textSize")),
            stronger_contrast: read(shell.get("strongerContrast")),
            color_filter: read(theirs["color_filter"].get("kind")),
            reduced_motion,
            ..Access::default()
        };
        for (key, field) in SWITCHES {
            *field(&mut out) = read(theirs[key].get("enable"));
        }
        out
    }

    /// From the state file; anything it doesn't know is off.
    pub fn from_state(state: &Value) -> Access {
        read(state.get("accessibility"))
    }

    /// On if either has it on.
    pub fn or(mut self, mut other: Access) -> Access {
        for (_, field) in SWITCHES {
            *field(&mut self) |= *field(&mut other);
        }
        self.stronger_contrast |= other.stronger_contrast;
        self.reduced_motion |= other.reduced_motion;
        self.text_size = self.text_size.max(other.text_size);
        if self.color_filter == Filter::None {
            self.color_filter = other.color_filter;
        }
        self
    }

    /// The parts of `now` that aren't as they were in `before`, over `self`.
    pub fn with_changes(mut self, mut before: Access, mut now: Access) -> Access {
        fn take<T: PartialEq + Copy>(mine: &mut T, before: T, now: T) {
            if before != now {
                *mine = now;
            }
        }
        for (_, field) in SWITCHES {
            take(field(&mut self), *field(&mut before), *field(&mut now));
        }
        take(
            &mut self.stronger_contrast,
            before.stronger_contrast,
            now.stronger_contrast,
        );
        take(
            &mut self.reduced_motion,
            before.reduced_motion,
            now.reduced_motion,
        );
        take(&mut self.text_size, before.text_size, now.text_size);
        take(
            &mut self.color_filter,
            before.color_filter,
            now.color_filter,
        );
        self
    }

    /// Over the `accessibility` table of a compositor config that is itself included over
    /// `base`. Only what differs from the two is written, so one that says nothing about any
    /// of it stays as it is.
    pub fn to_compositor(mut self, config: &mut Value, base: &Value) {
        let had = Access::of_user(&merged(base.clone(), config.clone()), &Map::new(), false);
        let mut set = |key: &str, name: &str, value: Value| {
            let table = &mut config["accessibility"];
            if !table.is_object() {
                *table = json!({});
            }
            if !table[key].is_object() {
                table[key] = json!({});
            }
            table[key][name] = value;
        };
        let mut before = had;
        for (key, field) in SWITCHES {
            let now = *field(&mut self);
            if now != *field(&mut before) {
                set(key, "enable", json!(now));
            }
        }
        if self.color_filter != had.color_filter {
            set("color_filter", "kind", json!(self.color_filter));
        }
    }

    /// Over a shell config.
    pub fn to_shell(self, config: &mut Value) {
        let mut set = |section: &str, key: &str, value: Value| {
            if !config[section].is_object() {
                config[section] = json!({});
            }
            config[section][key] = value;
        };
        set("accessibility", "textSize", json!(self.text_size));
        set(
            "accessibility",
            "strongerContrast",
            json!(self.stronger_contrast),
        );
        set("motion", "reduced", json!(self.reduced_motion));
    }
}

/// `over` laid over `under`, table by table, key by key.
pub fn merged(under: Value, over: Value) -> Value {
    match (under, over) {
        (Value::Object(mut under), Value::Object(over)) => {
            for (key, value) in over {
                let before = under.remove(&key).unwrap_or(Value::Null);
                under.insert(key, merged(before, value));
            }
            Value::Object(under)
        }
        (_, over) => over,
    }
}

/// The list for the user picked now, and what outlives them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Switches {
    /// Switched on at this screen.
    kept: Access,
    /// What applies now.
    pub now: Access,
}

impl Switches {
    pub fn new(kept: Access) -> Switches {
        Switches { kept, now: kept }
    }

    /// `theirs` come along with the user picked now.
    pub fn pick(&mut self, theirs: Access) {
        self.now = theirs.or(self.kept);
    }

    /// The list was changed on the screen. Returns what to keep.
    pub fn change(&mut self, wanted: Access) -> Access {
        self.kept = self.kept.with_changes(self.now, wanted);
        self.now = wanted;
        self.kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_users_settings_are_read_from_both_configs() {
        let compositor = json!({ "accessibility": {
            "zoom": { "enable": true, "level": 3.0 },
            "sticky_keys": { "enable": "yes" },
            "color_filter": { "kind": "grey", "strength": 1.0 }
        } });
        let shell = json!({ "textSize": "larger", "strongerContrast": true });
        assert_eq!(
            Access::of_user(&compositor, shell.as_object().unwrap(), true),
            Access {
                zoom: true,
                text_size: TextSize::Larger,
                stronger_contrast: true,
                reduced_motion: true,
                color_filter: Filter::Grey,
                ..Access::default()
            }
        );
        let odd = json!({ "accessibility": { "zoom": 3, "color_filter": { "kind": "red" } } });
        assert_eq!(
            Access::of_user(&odd, &Map::new(), false),
            Access::default(),
            "what it doesn't know is off"
        );
    }

    #[test]
    fn the_other_settings_of_a_table_stay() {
        let mut config = json!({
            "keyboard": { "layout": "hu" },
            "accessibility": {
                "zoom": { "enable": false, "level": 3.0 },
                "mouse_keys": { "enable": true, "speed": "fast" }
            }
        });
        Access {
            zoom: true,
            color_filter: Filter::Inverted,
            ..Access::default()
        }
        .to_compositor(&mut config, &json!({}));
        assert_eq!(
            config,
            json!({
                "keyboard": { "layout": "hu" },
                "accessibility": {
                    "zoom": { "enable": true, "level": 3.0 },
                    "mouse_keys": { "enable": false, "speed": "fast" },
                    "color_filter": { "kind": "inverted" }
                }
            })
        );
        // Everything off, and the config says nothing: hecate isn't told either.
        let mut config = json!({});
        Access::default().to_compositor(&mut config, &json!({}));
        assert_eq!(config, json!({}));
        // The system's own config has it on: switching it off has to be said.
        let base = json!({ "accessibility": { "zoom": { "enable": true } } });
        Access::default().to_compositor(&mut config, &base);
        assert_eq!(
            config,
            json!({ "accessibility": { "zoom": { "enable": false } } })
        );

        let mut shell = json!({ "accessibility": { "other": 1 }, "bar": {} });
        Access {
            text_size: TextSize::Large,
            reduced_motion: true,
            ..Access::default()
        }
        .to_shell(&mut shell);
        assert_eq!(
            shell,
            json!({
                "accessibility": { "other": 1, "textSize": "large", "strongerContrast": false },
                "motion": { "reduced": true },
                "bar": {}
            })
        );
    }

    #[test]
    fn what_is_switched_on_at_the_screen_stays_for_everyone() {
        let mut s = Switches::new(Access::default());
        let zoomer = Access {
            zoom: true,
            ..Access::default()
        };
        s.pick(zoomer);
        assert_eq!(s.now, zoomer);
        // Sticky keys on at the screen, while the zoom is that user's own.
        let wanted = Access {
            sticky_keys: true,
            ..zoomer
        };
        let kept = s.change(wanted);
        assert_eq!(s.now, wanted);
        assert_eq!(
            kept,
            Access {
                sticky_keys: true,
                ..Access::default()
            },
            "the user's zoom is not the screen's"
        );
        // The next user has the sticky keys too, and not the zoom.
        s.pick(Access::default());
        assert_eq!(s.now, kept);
    }

    #[test]
    fn a_users_own_setting_can_be_switched_off_until_another_is_picked() {
        let theirs = Access {
            zoom: true,
            ..Access::default()
        };
        let mut s = Switches::new(theirs);
        s.pick(theirs);
        assert_eq!(s.change(Access::default()), Access::default());
        assert_eq!(s.now, Access::default());
        s.pick(theirs);
        assert_eq!(s.now, theirs);
    }

    #[test]
    fn the_state_file_keeps_it() {
        let kept = Access {
            slow_keys: true,
            text_size: TextSize::Larger,
            ..Access::default()
        };
        let state = json!({ "last_user": "cakes", "accessibility": kept });
        assert_eq!(Access::from_state(&state), kept);
        assert_eq!(Access::from_state(&json!({})), Access::default());
        assert_eq!(
            Access::from_state(&json!({ "accessibility": [1] })),
            Access::default()
        );
    }
}
