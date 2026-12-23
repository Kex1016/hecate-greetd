//! A login, from the login screen's requests ([`Up`]) to greetd's requests, and greetd's
//! answers back to the screen ([`Down`]).
//!
//! - One greetd session at a time, owned by one conversation id. A `start` cancels the open
//!   session (and waits for that cancel's own answer) before it creates the next.
//! - Anything for an id that isn't the one in flight is dropped: a late answer or cancel from
//!   the screen can't touch another user's session.
//! - greetd's `info` and `error` lines need an empty response before PAM goes on; that is sent
//!   here, the screen only shows them.
//! - `success` for a conversation means greetd will start a session for that user. Nothing
//!   starts until the screen asks with `launch`, and only for that conversation.
//! - A failed or cancelled conversation is cancelled with greetd too, so the next
//!   `create_session` never meets "a session is already being configured".
//! - A name that was typed, and isn't one the screen shows ([`Login::show`]), is never told
//!   apart from a name nobody has: the same question, the same answer after the same wait, no
//!   notice before its password was right, and no word of it in the log (people type passwords
//!   there).

use std::io;
use std::time::{Duration, Instant};

use crate::greetd::{AuthMessageType, ErrorType, Greetd, Request, Response};
use crate::link::{Down, Up};
use crate::sessions::Session;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No session with greetd.
    Idle,
    /// greetd asked something and waits for the answer.
    Asked,
    /// greetd waits on PAM (a request is in flight, never seen between calls).
    Waiting,
    /// Authenticated: greetd will start a session on `start_session`.
    Ready,
    /// The session is started: greetd waits for the greeter to exit.
    Launched,
}

/// What the supervisor does next.
#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    /// Tell the screen.
    Say(Down),
    /// greetd took the session: remember it and hand the screen over.
    Launched { user: String, session: String },
}

/// What a failure says when the password was right but expired, and no new one was set.
pub const NOT_CHANGED: &str = "The password was not changed.";

/// The soonest a typed name's failure is answered. PAM's own wait after a wrong password is
/// 2 s, half more or less; an account that is refused without one mustn't stand out.
const FAIL_AFTER: Duration = Duration::from_secs(3);

/// The longest name asked of greetd. Linux takes 32 bytes, a directory service a few more.
const MAX_NAME: usize = 256;

/// A conversation for a name the screen doesn't show.
#[derive(Debug, Default)]
struct Typed {
    /// Nobody can log in as this: greetd isn't asked (or already said no), the question is ours.
    nobody: bool,
    /// greetd asked again after an answer, so the first one was right.
    right: bool,
    /// Notices from before that.
    held: Vec<Out>,
}

pub struct Login<G> {
    greetd: G,
    phase: Phase,
    /// The conversation that owns greetd's session.
    current: Option<u64>,
    user: String,
    /// The names the screen shows.
    shown: Vec<String>,
    typed: Option<Typed>,
    /// When the last answer came in.
    answered: Option<Instant>,
    fail_after: Duration,
}

impl<G: Greetd> Login<G> {
    pub fn new(greetd: G) -> Login<G> {
        Login {
            greetd,
            phase: Phase::Idle,
            current: None,
            user: String::new(),
            shown: Vec::new(),
            typed: None,
            answered: None,
            fail_after: FAIL_AFTER,
        }
    }

    /// The names the screen shows from now on.
    pub fn show<S: Into<String>>(&mut self, names: impl IntoIterator<Item = S>) {
        self.shown = names.into_iter().map(Into::into).collect();
    }

    /// The session was started; nothing else happens on this connection.
    pub fn launched(&self) -> bool {
        self.phase == Phase::Launched
    }

    /// What the screen asked; `sessions` resolves a launch's session id.
    pub fn handle(&mut self, up: Up, sessions: &[Session]) -> Vec<Out> {
        if self.phase == Phase::Launched {
            return Vec::new();
        }
        match &up {
            Up::Select { .. } => Vec::new(),
            Up::Start { id, user } => {
                let id = *id;
                self.close();
                self.current = Some(id);
                self.user = user.clone();
                self.phase = Phase::Waiting;
                if self.shown.contains(user) {
                    crate::log(format!("conversation {id} for {user}"));
                } else {
                    crate::log(format!("conversation {id} for a typed name"));
                    self.typed = Some(Typed::default());
                    if user.is_empty()
                        || user.len() > MAX_NAME
                        || user.chars().any(char::is_control)
                    {
                        return vec![self.ask_anyway(id)];
                    }
                }
                let response = self.greetd.request(Request::CreateSession {
                    username: user.clone(),
                });
                self.answer(id, response)
            }
            Up::Answer { id, text } if self.current == Some(*id) && self.phase == Phase::Asked => {
                let id = *id;
                self.phase = Phase::Waiting;
                self.answered = Some(Instant::now());
                if self.typed.as_ref().is_some_and(|t| t.nobody) {
                    return vec![self.fail(id, String::new())];
                }
                let response = self.greetd.request(Request::PostAuthMessageResponse {
                    response: Some(text.clone()),
                });
                self.answer(id, response)
            }
            Up::Cancel { id } if self.current == Some(*id) => {
                self.close();
                Vec::new()
            }
            Up::Launch { id, session }
                if self.current == Some(*id) && self.phase == Phase::Ready =>
            {
                let id = *id;
                self.launch(id, session, sessions)
            }
            // Not the conversation in flight, or not its turn.
            _ => Vec::new(),
        }
    }

    /// The screen that owned the conversation is gone: cancel whatever it left open.
    pub fn reset(&mut self) {
        if self.phase != Phase::Launched {
            self.close();
        }
    }

    /// Cancel greetd's session, if there is one, and wait for that cancel's answer.
    fn close(&mut self) {
        if self.phase != Phase::Idle && !self.typed.as_ref().is_some_and(|t| t.nobody) {
            match self.greetd.request(Request::CancelSession) {
                Ok(Response::Success) => {}
                Ok(other) => crate::log(format!("greetd answered a cancel with {other:?}")),
                Err(e) => crate::log(format!("greetd: cancelling: {e}")),
            }
        }
        self.phase = Phase::Idle;
        self.current = None;
        self.typed = None;
        self.answered = None;
    }

    /// The question a typed name gets when greetd has none: it is asked for a password like
    /// anyone, and told no.
    fn ask_anyway(&mut self, id: u64) -> Out {
        self.phase = Phase::Asked;
        if let Some(typed) = &mut self.typed {
            typed.nobody = true;
            typed.held.clear();
        }
        Out::Say(Down::Prompt {
            id,
            text: "Password: ".into(),
            secret: true,
        })
    }

    /// The conversation failed: closed with greetd, and said to the screen. A typed name's
    /// first question fails without a word of why, and never sooner than another's.
    fn fail(&mut self, id: u64, mut text: String) -> Out {
        let answered = self.answered;
        let blank = self.typed.as_ref().is_some_and(|t| !t.right);
        self.close();
        if blank {
            text.clear();
            if let Some(at) = answered {
                std::thread::sleep(self.fail_after.saturating_sub(at.elapsed()));
            }
        }
        Out::Say(Down::Failure { id, text })
    }

    /// A notice, or `None` while a typed name's are held back.
    fn notice(&mut self, down: Down) -> Option<Out> {
        match &mut self.typed {
            Some(typed) if !typed.right => {
                typed.held.push(Out::Say(down));
                None
            }
            _ => Some(Out::Say(down)),
        }
    }

    /// The first answer was right: what was held back may be said now.
    fn right(&mut self) -> Vec<Out> {
        match &mut self.typed {
            Some(typed) if self.answered.is_some() => {
                typed.right = true;
                std::mem::take(&mut typed.held)
            }
            _ => Vec::new(),
        }
    }

    /// greetd's answer to a request of conversation `id`, and the empty responses its
    /// notices need, until it asks something, succeeds or fails.
    fn answer(&mut self, id: u64, mut response: io::Result<Response>) -> Vec<Out> {
        let mut out = Vec::new();
        loop {
            match response {
                Ok(Response::AuthMessage {
                    auth_message_type,
                    auth_message,
                }) => match auth_message_type {
                    AuthMessageType::Visible | AuthMessageType::Secret => {
                        self.phase = Phase::Asked;
                        out.extend(self.right());
                        out.push(Out::Say(Down::Prompt {
                            id,
                            text: auth_message,
                            secret: auth_message_type == AuthMessageType::Secret,
                        }));
                        return out;
                    }
                    AuthMessageType::Info | AuthMessageType::Error => {
                        let text = auth_message.trim().to_owned();
                        out.extend(self.notice(if auth_message_type == AuthMessageType::Info {
                            Down::Info { id, text }
                        } else {
                            Down::Error { id, text }
                        }));
                        response = self
                            .greetd
                            .request(Request::PostAuthMessageResponse { response: None });
                    }
                },
                Ok(Response::Success) => {
                    self.phase = Phase::Ready;
                    out.extend(self.right());
                    out.push(Out::Say(Down::Success { id }));
                    return out;
                }
                Ok(Response::Error {
                    error_type,
                    description,
                }) => {
                    crate::log(format!("greetd: {error_type:?}: {description}"));
                    // A wrong answer is said as one; anything else in greetd's words.
                    let text = match error_type {
                        _ if description.contains("pam_chauthtok") => NOT_CHANGED.to_owned(),
                        ErrorType::AuthError => String::new(),
                        ErrorType::Error => description,
                    };
                    if self.typed.is_some() && self.answered.is_none() {
                        // Refused before a question: closed with greetd, asked by us.
                        let _ = self.greetd.request(Request::CancelSession);
                        out.push(self.ask_anyway(id));
                    } else {
                        out.push(self.fail(id, text));
                    }
                    return out;
                }
                Err(e) => {
                    crate::log(format!("greetd: {e}"));
                    self.close();
                    out.push(Out::Say(Down::Failure {
                        id,
                        text: format!("greetd can't be reached: {e}"),
                    }));
                    return out;
                }
            }
        }
    }

    fn launch(&mut self, id: u64, session: &str, sessions: &[Session]) -> Vec<Out> {
        let Some(s) = sessions.iter().find(|s| s.id == session) else {
            self.close();
            return vec![Out::Say(Down::LaunchFailed {
                id,
                text: format!("There is no session {session:?}."),
            })];
        };
        let mut env = vec![
            "XDG_SESSION_TYPE=wayland".to_owned(),
            format!("XDG_SESSION_DESKTOP={}", s.id),
        ];
        if !s.desktop_names.is_empty() {
            env.push(format!("XDG_CURRENT_DESKTOP={}", s.desktop_names.join(":")));
        }
        crate::log(format!("starting {} for {}", s.id, self.user));
        match self.greetd.request(Request::StartSession {
            cmd: s.exec.clone(),
            env,
        }) {
            Ok(Response::Success) => {
                self.phase = Phase::Launched;
                vec![Out::Launched {
                    user: self.user.clone(),
                    session: s.id.clone(),
                }]
            }
            Ok(Response::Error { description, .. }) => {
                crate::log(format!("greetd didn't start {}: {description}", s.id));
                self.close();
                vec![Out::Say(Down::LaunchFailed {
                    id,
                    text: description,
                })]
            }
            Ok(other) => {
                crate::log(format!("greetd answered start_session with {other:?}"));
                self.close();
                vec![Out::Say(Down::LaunchFailed {
                    id,
                    text: "greetd didn't start the session.".into(),
                })]
            }
            Err(e) => {
                self.close();
                vec![Out::Say(Down::LaunchFailed {
                    id,
                    text: format!("greetd can't be reached: {e}"),
                })]
            }
        }
    }
}

#[cfg(test)]
mod tests;
