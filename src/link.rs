//! The line between the supervisor and the login screen (`hecate-shell greeter`): a socket
//! pair, the screen's end as fd [`CHILD_FD`] (named in `HECATE_GREETD_FD`), one JSON object
//! per line each way. hecate's `panels/lock/greeter/link.rs` is the other side; the two must
//! agree.
//!
//! The screen never talks to greetd. It says what the user did ([`Up`]); the supervisor does
//! the greetd requests ([`crate::login`]) and says what greetd answered ([`Down`]), each tagged
//! with the conversation's id.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::Sender;

use serde::{Deserialize, Serialize};

use crate::access::Access;
use crate::sys;

/// The fd the login screen finds its end on.
pub const CHILD_FD: i32 = 3;
pub const FD_ENV: &str = "HECATE_GREETD_FD";
/// The longest line the screen may send (an answer is at most 512 bytes).
const MAX_LINE: usize = 16 << 10;

/// Login screen to supervisor.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Up {
    /// Another user is picked: their keyboard and monitor layout.
    Select {
        user: String,
    },
    /// Open a conversation for `user`, in place of any open one.
    Start {
        id: u64,
        user: String,
    },
    /// The answer to the last prompt.
    Answer {
        id: u64,
        text: String,
    },
    Cancel {
        id: u64,
    },
    /// Start `session` (an id from [`Choices::sessions`]) once authenticated.
    Launch {
        id: u64,
        session: String,
    },
    /// The accessibility list was changed: all of it, as it should be now.
    Access(Access),
}

impl Drop for Up {
    fn drop(&mut self) {
        if let Up::Answer { text, .. } = self {
            sys::wipe_string(text);
        }
    }
}

impl std::fmt::Debug for Up {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Up::Select { user } => write!(f, "select({user})"),
            Up::Start { id, user } => write!(f, "start({id}, {user})"),
            Up::Answer { id, .. } => write!(f, "answer({id}, ..)"),
            Up::Cancel { id } => write!(f, "cancel({id})"),
            Up::Launch { id, session } => write!(f, "launch({id}, {session})"),
            Up::Access(access) => write!(f, "{access:?}"),
        }
    }
}

/// Supervisor to login screen.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Down {
    Choices(Choices),
    /// What the accessibility list says now (another user was picked).
    Access(Access),
    Prompt {
        id: u64,
        text: String,
        secret: bool,
    },
    Info {
        id: u64,
        text: String,
    },
    Error {
        id: u64,
        text: String,
    },
    Success {
        id: u64,
    },
    /// The conversation is over without a login. An empty `text` is a wrong answer
    /// ("That's not it."), anything else greetd's words.
    Failure {
        id: u64,
        text: String,
    },
    LaunchFailed {
        id: u64,
        text: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Choices {
    /// Who the screen offers; nobody when it doesn't list users.
    pub users: Vec<UserChoice>,
    /// Whether it lists users. Off, every login starts at a typed name.
    pub list_users: bool,
    pub sessions: Vec<SessionChoice>,
    pub user: Option<String>,
    pub session: Option<String>,
    pub last_sessions: BTreeMap<String, String>,
    pub access: Access,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct UserChoice {
    pub name: String,
    pub display_name: String,
    /// The directory their picture is in, as `.face`: a copy of the greeter's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct SessionChoice {
    pub id: String,
    pub name: String,
}

/// Write one line to the screen.
pub fn send(stream: &mut UnixStream, down: &Down) -> io::Result<()> {
    let mut line = serde_json::to_vec(down).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line)
}

/// What the reader thread hands the supervisor's loop.
#[derive(Debug)]
pub enum Heard {
    Up(Up),
    /// The screen closed its end (it exited or was killed).
    Closed,
}

/// Read the screen's lines into `out` until it closes its end. Each line is wiped once
/// parsed: answers are in them.
pub fn read(stream: UnixStream, out: Sender<Heard>) {
    let mut lines = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = match lines
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
        {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        if line.len() > MAX_LINE {
            sys::wipe(&mut line);
            crate::log("the login screen sent a line too long to be one; closing");
            break;
        }
        let up = serde_json::from_slice::<Up>(&line);
        sys::wipe(&mut line);
        match up {
            Ok(up) => {
                if out.send(Heard::Up(up)).is_err() {
                    return;
                }
            }
            Err(e) => crate::log(format!("a line from the login screen that isn't one: {e}")),
        }
    }
    let _ = out.send(Heard::Closed);
}
