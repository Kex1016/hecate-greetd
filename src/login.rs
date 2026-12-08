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

use std::io;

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

pub struct Login<G> {
    greetd: G,
    phase: Phase,
    /// The conversation that owns greetd's session.
    current: Option<u64>,
    user: String,
}

impl<G: Greetd> Login<G> {
    pub fn new(greetd: G) -> Login<G> {
        Login {
            greetd,
            phase: Phase::Idle,
            current: None,
            user: String::new(),
        }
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
                crate::log(format!("conversation {id} for {user}"));
                self.current = Some(id);
                self.user = user.clone();
                self.phase = Phase::Waiting;
                let response = self.greetd.request(Request::CreateSession {
                    username: user.clone(),
                });
                self.answer(id, response)
            }
            Up::Answer { id, text } if self.current == Some(*id) && self.phase == Phase::Asked => {
                let id = *id;
                self.phase = Phase::Waiting;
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
        if self.phase != Phase::Idle {
            match self.greetd.request(Request::CancelSession) {
                Ok(Response::Success) => {}
                Ok(other) => crate::log(format!("greetd answered a cancel with {other:?}")),
                Err(e) => crate::log(format!("greetd: cancelling: {e}")),
            }
        }
        self.phase = Phase::Idle;
        self.current = None;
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
                        out.push(Out::Say(Down::Prompt {
                            id,
                            text: auth_message,
                            secret: auth_message_type == AuthMessageType::Secret,
                        }));
                        return out;
                    }
                    AuthMessageType::Info | AuthMessageType::Error => {
                        let text = auth_message.trim().to_owned();
                        out.push(Out::Say(if auth_message_type == AuthMessageType::Info {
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
                        ErrorType::AuthError => String::new(),
                        ErrorType::Error => description,
                    };
                    self.close();
                    out.push(Out::Say(Down::Failure { id, text }));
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
