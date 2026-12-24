//! The login against a fake greetd on the other end of a socket, framed as greetd frames, with
//! greetd's rules: one session being configured at a time, every auth message needs a
//! response, and a failed authentication ends the session.

use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::greetd::{Client, read_frame, write_frame};

#[derive(Debug, Clone, Copy)]
enum Account {
    Password(&'static str),
    /// No password: ready as soon as the session opens.
    Open,
    /// A fingerprint notice, then a password, then a one-time code.
    TwoStep(&'static str, &'static str),
    /// Refused with greetd's own words once the password is in, whatever it is.
    Closed,
    /// The right password, but it has expired: the new one is asked for twice.
    Expired(&'static str),
}

/// Requests as greetd saw them (passwords as `<answer>` unless `keep` is on).
type Seen = Arc<Mutex<Vec<Value>>>;

struct Fake {
    accounts: Vec<(&'static str, Account)>,
    /// Answer a cancel only after this long (greetd is never that slow; Quickshell's race
    /// needed a cancel and a create in flight together).
    slow_cancel: Duration,
    /// Hang up after this many requests.
    hang_up_after: Option<usize>,
}

/// Where a session is in its conversation.
#[derive(Debug)]
struct Configuring {
    account: Account,
    step: u32,
    authenticated: bool,
}

fn serve(fake: Fake, mut stream: UnixStream, seen: Seen) {
    let mut session: Option<Configuring> = None;
    let mut count = 0;
    loop {
        let Ok(body) = read_frame(&mut stream) else {
            return;
        };
        count += 1;
        if fake.hang_up_after.is_some_and(|n| count > n) {
            return;
        }
        let req: Value = serde_json::from_slice(&body).unwrap();
        let mut logged = req.clone();
        if logged["response"].is_string() {
            logged["response"] = json!("<answer>");
        }
        seen.lock().unwrap().push(logged);
        let error =
            |kind: &str, d: &str| json!({ "type": "error", "error_type": kind, "description": d });
        let ask = |kind: &str, m: &str| json!({ "type": "auth_message", "auth_message_type": kind, "auth_message": m });
        let resp = match req["type"].as_str().unwrap() {
            "create_session" => {
                if session.is_some() {
                    error("error", "a session is already being configured")
                } else {
                    let name = req["username"].as_str().unwrap();
                    match fake.accounts.iter().find(|(n, _)| *n == name) {
                        None => error("error", "pam_start: unknown user"),
                        Some((_, account)) => {
                            let account = *account;
                            let mut s = Configuring {
                                account,
                                step: 0,
                                authenticated: false,
                            };
                            let r = match account {
                                Account::Open => {
                                    s.authenticated = true;
                                    json!({ "type": "success" })
                                }
                                Account::Password(_) | Account::Closed | Account::Expired(_) => {
                                    ask("secret", "Password: ")
                                }
                                Account::TwoStep(..) => {
                                    ask("info", "Place your finger on the reader")
                                }
                            };
                            session = Some(s);
                            r
                        }
                    }
                }
            }
            "post_auth_message_response" => match session.as_mut() {
                None => error("error", "no session"),
                Some(s) => {
                    let answer = req["response"].as_str();
                    s.step += 1;
                    let r = match (s.account, s.step, answer) {
                        (Account::Password(pw), 1, Some(a)) if a == pw => {
                            s.authenticated = true;
                            json!({ "type": "success" })
                        }
                        (Account::TwoStep(..), 1, None) => ask("secret", "Password: "),
                        (Account::TwoStep(pw, _), 2, Some(a)) if a == pw => {
                            ask("visible", "Verification code: ")
                        }
                        (Account::TwoStep(_, code), 3, Some(a)) if a == code => {
                            s.authenticated = true;
                            json!({ "type": "success" })
                        }
                        (Account::Closed, 1, Some(_)) => {
                            error("error", "pam_acct_mgmt: AUTHTOK_EXPIRED")
                        }
                        (Account::Expired(pw), 1, Some(a)) if a == pw => {
                            ask("error", "You are required to change your password.")
                        }
                        (Account::Expired(_), 2, None) => ask("secret", "New password: "),
                        (Account::Expired(_), 3, Some(_)) => ask("secret", "Retype new password: "),
                        (Account::Expired(_), 4, Some("new")) => {
                            s.authenticated = true;
                            json!({ "type": "success" })
                        }
                        (Account::Expired(_), 4, Some(_)) => {
                            error("error", "pam_chauthtok: AUTHTOK_ERR")
                        }
                        _ => error("auth_error", "pam_authenticate: AUTH_ERR"),
                    };
                    if r["type"] == "error" {
                        session = None;
                    }
                    r
                }
            },
            "start_session" => match &session {
                Some(s) if s.authenticated => {
                    session = None;
                    json!({ "type": "success" })
                }
                _ => error("error", "session not authenticated"),
            },
            "cancel_session" => {
                std::thread::sleep(fake.slow_cancel);
                session = None;
                json!({ "type": "success" })
            }
            other => panic!("unknown request {other}"),
        };
        write_frame(&mut stream, &serde_json::to_vec(&resp).unwrap()).unwrap();
    }
}

fn rig(fake: Fake) -> (Login<Client<UnixStream>>, Seen, JoinHandle<()>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let handle = std::thread::spawn(move || serve(fake, theirs, s));
    let mut login = Login::new(Client::new(ours));
    login.fail_after = Duration::from_millis(60);
    login.show(["cakes", "guest", "otp", "nobody", "closed", "expired"]);
    (login, seen, handle)
}

fn accounts() -> Fake {
    Fake {
        accounts: vec![
            ("cakes", Account::Password("right")),
            ("guest", Account::Open),
            ("otp", Account::TwoStep("right", "123456")),
            ("closed", Account::Closed),
            ("expired", Account::Expired("right")),
        ],
        slow_cancel: Duration::ZERO,
        hang_up_after: None,
    }
}

fn sessions() -> Vec<Session> {
    vec![Session {
        id: "hecate".into(),
        name: "hecate".into(),
        comment: String::new(),
        exec: vec!["hecate".into()],
        desktop_names: vec!["hecate".into()],
    }]
}

fn start(id: u64, user: &str) -> Up {
    Up::Start {
        id,
        user: user.into(),
    }
}

fn answer(id: u64, text: &str) -> Up {
    Up::Answer {
        id,
        text: text.into(),
    }
}

fn say(down: Down) -> Out {
    Out::Say(down)
}

fn prompt(id: u64) -> Out {
    say(Down::Prompt {
        id,
        text: "Password: ".into(),
        secret: true,
    })
}

fn types(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|v| v["type"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn the_right_password_logs_in_and_launches() {
    let (mut login, seen, _) = rig(accounts());
    let s = sessions();
    assert_eq!(login.handle(start(1, "cakes"), &s), vec![prompt(1)]);
    assert_eq!(
        login.handle(answer(1, "right"), &s),
        vec![say(Down::Success { id: 1 })]
    );
    assert!(!login.launched(), "authenticated, nothing started yet");
    let out = login.handle(
        Up::Launch {
            id: 1,
            session: "hecate".into(),
        },
        &s,
    );
    assert_eq!(
        out,
        vec![Out::Launched {
            user: "cakes".into(),
            session: "hecate".into()
        }]
    );
    assert!(login.launched());
    let start = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        start,
        json!({
            "type": "start_session",
            "cmd": ["hecate"],
            "env": ["XDG_SESSION_TYPE=wayland", "XDG_SESSION_DESKTOP=hecate", "XDG_CURRENT_DESKTOP=hecate"]
        })
    );
    // Nothing more goes to greetd after the launch.
    assert!(login.handle(start_up(2), &s).is_empty());
    login.reset();
    assert_eq!(types(&seen).last().unwrap(), "start_session");
}

fn start_up(id: u64) -> Up {
    start(id, "cakes")
}

#[test]
fn a_wrong_password_fails_and_closes_the_session() {
    let (mut login, seen, _) = rig(accounts());
    let s = sessions();
    login.handle(start(1, "cakes"), &s);
    assert_eq!(
        login.handle(answer(1, "wrong"), &s),
        vec![say(Down::Failure {
            id: 1,
            text: String::new()
        })]
    );
    // The next try opens a new session without greetd refusing it.
    assert_eq!(login.handle(start(2, "cakes"), &s), vec![prompt(2)]);
    assert_eq!(
        login.handle(answer(2, "right"), &s),
        vec![say(Down::Success { id: 2 })]
    );
    // A late answer for the failed conversation goes nowhere.
    let before = seen.lock().unwrap().len();
    assert!(login.handle(answer(1, "right"), &s).is_empty());
    assert_eq!(seen.lock().unwrap().len(), before, "greetd never heard it");
}

#[test]
fn a_passwordless_account_is_ready_but_starts_nothing_by_itself() {
    let (mut login, seen, _) = rig(accounts());
    let s = sessions();
    assert_eq!(
        login.handle(start(7, "guest"), &s),
        vec![say(Down::Success { id: 7 })]
    );
    assert!(!login.launched());
    assert_eq!(
        types(&seen),
        ["create_session"],
        "no start_session without a launch"
    );
    // A launch for another id starts nothing.
    assert!(
        login
            .handle(
                Up::Launch {
                    id: 8,
                    session: "hecate".into()
                },
                &s
            )
            .is_empty()
    );
    assert_eq!(types(&seen), ["create_session"]);
}

#[test]
fn a_cancel_then_a_create_never_takes_the_cancels_success_for_a_login() {
    // greetd slow to answer the cancel: the create must wait for it and get its own answer.
    let (mut login, seen, _) = rig(Fake {
        slow_cancel: Duration::from_millis(80),
        ..accounts()
    });
    let s = sessions();
    assert_eq!(login.handle(start(1, "cakes"), &s), vec![prompt(1)]);
    // Switching to an account with a password: cancel, then create.
    let out = login.handle(start(2, "otp"), &s);
    assert_eq!(
        out,
        vec![
            say(Down::Info {
                id: 2,
                text: "Place your finger on the reader".into()
            }),
            say(Down::Prompt {
                id: 2,
                text: "Password: ".into(),
                secret: true
            })
        ],
        "the cancel's success is not the new session's"
    );
    assert!(
        !out.iter()
            .any(|o| matches!(o, Out::Say(Down::Success { .. })))
    );
    assert_eq!(
        types(&seen),
        [
            "create_session",
            "cancel_session",
            "create_session",
            "post_auth_message_response"
        ]
    );
    // The same with an explicit cancel from the screen right before the next start.
    assert!(login.handle(Up::Cancel { id: 2 }, &s).is_empty());
    assert_eq!(login.handle(start(3, "cakes"), &s), vec![prompt(3)]);
    // A cancel of a conversation that is over does nothing.
    let before = seen.lock().unwrap().len();
    assert!(login.handle(Up::Cancel { id: 2 }, &s).is_empty());
    assert_eq!(seen.lock().unwrap().len(), before);
}

#[test]
fn a_notice_a_password_and_a_code() {
    let (mut login, seen, _) = rig(accounts());
    let s = sessions();
    login.handle(start(1, "otp"), &s);
    assert_eq!(
        login.handle(answer(1, "right"), &s),
        vec![say(Down::Prompt {
            id: 1,
            text: "Verification code: ".into(),
            secret: false
        })]
    );
    assert_eq!(
        login.handle(answer(1, "123456"), &s),
        vec![say(Down::Success { id: 1 })]
    );
    // The notice was acknowledged with an empty response, the answers were not empty.
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[1],
        json!({ "type": "post_auth_message_response", "response": null })
    );
    assert_eq!(seen[2]["response"], "<answer>");
}

#[test]
fn greetds_own_errors_are_said_in_its_words() {
    let (mut login, _, _) = rig(accounts());
    let s = sessions();
    assert_eq!(
        login.handle(start(1, "nobody"), &s),
        vec![say(Down::Failure {
            id: 1,
            text: "pam_start: unknown user".into()
        })]
    );
    // Not left half-open: the next conversation starts cleanly.
    assert_eq!(login.handle(start(2, "cakes"), &s), vec![prompt(2)]);
    // An answer before any prompt was asked again is not sent.
    assert_eq!(login.handle(answer(2, "wrong"), &s).len(), 1);
    assert!(login.handle(answer(2, "again"), &s).is_empty());
}

#[test]
fn a_launch_greetd_refuses_or_an_unknown_session_comes_back() {
    let (mut login, _, _) = rig(accounts());
    let s = sessions();
    login.handle(start(1, "guest"), &s);
    assert_eq!(
        login.handle(
            Up::Launch {
                id: 1,
                session: "plasma".into()
            },
            &s
        ),
        vec![say(Down::LaunchFailed {
            id: 1,
            text: "There is no session \"plasma\".".into()
        })]
    );
    assert!(!login.launched());
    // The session was cancelled: a launch now is out of turn.
    assert!(
        login
            .handle(
                Up::Launch {
                    id: 1,
                    session: "hecate".into()
                },
                &s
            )
            .is_empty()
    );
}

#[test]
fn greetd_hanging_up_is_a_failure_not_a_login() {
    let (mut login, _, handle) = rig(Fake {
        hang_up_after: Some(1),
        ..accounts()
    });
    let s = sessions();
    assert_eq!(login.handle(start(1, "cakes"), &s), vec![prompt(1)]);
    let out = login.handle(answer(1, "right"), &s);
    handle.join().unwrap();
    assert!(
        matches!(&out[..], [Out::Say(Down::Failure { id: 1, text })] if text.starts_with("greetd can't be reached")),
        "{out:?}"
    );
    assert!(!login.launched());
}

#[test]
fn the_screen_going_away_cancels_its_session() {
    let (mut login, seen, _) = rig(accounts());
    let s = sessions();
    login.handle(start(1, "cakes"), &s);
    login.reset();
    assert_eq!(types(&seen), ["create_session", "cancel_session"]);
    // Nothing open: nothing to cancel.
    login.reset();
    assert_eq!(types(&seen).len(), 2);
}

#[test]
fn answers_never_show_in_debug_output() {
    let up = answer(1, "hunter2");
    assert!(!format!("{up:?}").contains("hunter2"));
    let req = Request::PostAuthMessageResponse {
        response: Some("hunter2".into()),
    };
    assert!(!format!("{req:?}").contains("hunter2"));
}

fn failure(id: u64, text: &str) -> Out {
    say(Down::Failure {
        id,
        text: text.into(),
    })
}

/// `user` typed on a screen that shows nobody, then `password`: what the screen hears, and how
/// long the answer took.
fn typed(user: &str, password: &str) -> (Vec<Out>, Vec<Out>, Duration) {
    let (mut login, _, _) = rig(accounts());
    login.show([""; 0]);
    let s = sessions();
    let asked = login.handle(start(1, user), &s);
    let at = std::time::Instant::now();
    let said = login.handle(answer(1, password), &s);
    (asked, said, at.elapsed())
}

#[test]
fn a_typed_name_gets_the_same_answers_whether_it_exists_or_not() {
    // A wrong password, a name nobody has, a closed account, one with a notice before the
    // question: the same question, the same answer, and never sooner than the wait.
    for user in ["cakes", "stranger", "closed", "otp", "with\0nul"] {
        let (asked, said, took) = typed(user, "wrong");
        assert_eq!(asked, vec![prompt(1)], "{user:?}");
        assert_eq!(said, vec![failure(1, "")], "{user:?}");
        assert!(took >= Duration::from_millis(60), "{user:?}: {took:?}");
    }
}

#[test]
fn a_typed_name_with_the_right_password_logs_in() {
    let (_, said, _) = typed("cakes", "right");
    assert_eq!(said, vec![say(Down::Success { id: 1 })]);
}

#[test]
fn a_name_nobody_can_have_never_reaches_greetd() {
    let long = "a".repeat(300);
    for user in ["with\0nul", "new\nline", long.as_str(), ""] {
        let (mut login, seen, _) = rig(accounts());
        login.show([""; 0]);
        let s = sessions();
        assert_eq!(login.handle(start(1, user), &s), vec![prompt(1)]);
        assert_eq!(login.handle(answer(1, "right"), &s), vec![failure(1, "")]);
        assert!(types(&seen).is_empty(), "{user:?}");
        // and the next conversation is a real one
        assert_eq!(login.handle(start(2, "cakes"), &s), vec![prompt(2)]);
        assert_eq!(
            login.handle(answer(2, "right"), &s),
            vec![say(Down::Success { id: 2 })]
        );
    }
}

#[test]
fn a_typed_name_hears_the_notices_once_its_password_was_right() {
    let (_, said, _) = typed("otp", "right");
    assert_eq!(
        said,
        vec![
            say(Down::Info {
                id: 1,
                text: "Place your finger on the reader".into()
            }),
            say(Down::Prompt {
                id: 1,
                text: "Verification code: ".into(),
                secret: false
            })
        ]
    );
}

#[test]
fn an_expired_password_is_changed_on_the_way_in() {
    let (mut login, _, _) = rig(accounts());
    let s = sessions();
    let ask = |text: &str| {
        say(Down::Prompt {
            id: 1,
            text: text.into(),
            secret: true,
        })
    };
    login.handle(start(1, "expired"), &s);
    assert_eq!(
        login.handle(answer(1, "right"), &s),
        vec![
            say(Down::Error {
                id: 1,
                text: "You are required to change your password.".into()
            }),
            ask("New password: ")
        ]
    );
    assert_eq!(
        login.handle(answer(1, "new"), &s),
        vec![ask("Retype new password: ")]
    );
    assert_eq!(
        login.handle(answer(1, "new"), &s),
        vec![say(Down::Success { id: 1 })]
    );
}

#[test]
fn an_expired_password_that_was_not_changed_opens_nothing() {
    for shown in [true, false] {
        let (mut login, seen, _) = rig(accounts());
        if !shown {
            login.show([""; 0]);
        }
        let s = sessions();
        login.handle(start(1, "expired"), &s);
        login.handle(answer(1, "right"), &s);
        login.handle(answer(1, "new"), &s);
        assert_eq!(
            login.handle(answer(1, "other"), &s),
            vec![failure(1, NOT_CHANGED)]
        );
        // A launch now is out of turn, as it is after leaving half-way.
        let launch = |id| Up::Launch {
            id,
            session: "hecate".into(),
        };
        assert!(login.handle(launch(1), &s).is_empty());
        login.handle(start(2, "expired"), &s);
        login.handle(answer(2, "right"), &s);
        login.handle(Up::Cancel { id: 2 }, &s);
        assert!(login.handle(launch(2), &s).is_empty());
        assert!(!types(&seen).iter().any(|t| t == "start_session"));
    }
}
