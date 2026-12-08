//! greetd's IPC: a u32 length in native byte order, then that many bytes of JSON, each way.
//!
//! greetd answers every request with exactly one response, in order, and says nothing on its
//! own. [`Client::request`] writes one request and reads its response before it returns, so a
//! response is never taken for another request's: the `success` of a `cancel_session` can't
//! pass for a `create_session` that needs no password (what Quickshell's client got wrong).

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;

use serde::{Deserialize, Serialize};

use crate::sys;

/// Anything bigger isn't greetd's.
const MAX_RESPONSE: usize = 64 << 10;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    CreateSession { username: String },
    PostAuthMessageResponse { response: Option<String> },
    StartSession { cmd: Vec<String>, env: Vec<String> },
    CancelSession,
}

impl Drop for Request {
    fn drop(&mut self) {
        // An answer is a password more often than not.
        if let Request::PostAuthMessageResponse {
            response: Some(text),
        } = self
        {
            sys::wipe_string(text);
        }
    }
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Request::CreateSession { username } => write!(f, "create_session({username})"),
            Request::PostAuthMessageResponse { response } => write!(
                f,
                "post_auth_message_response({})",
                if response.is_some() { ".." } else { "null" }
            ),
            Request::StartSession { cmd, .. } => write!(f, "start_session({cmd:?})"),
            Request::CancelSession => f.write_str("cancel_session"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMessageType {
    Visible,
    Secret,
    Info,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorType {
    AuthError,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Success,
    Error {
        error_type: ErrorType,
        description: String,
    },
    AuthMessage {
        auth_message_type: AuthMessageType,
        auth_message: String,
    },
}

/// What a greetd connection does; [`Client`] over the socket, a fake in tests and the preview.
pub trait Greetd {
    /// Send `request` and wait for its response.
    fn request(&mut self, request: Request) -> io::Result<Response>;
}

/// greetd over its socket (`GREETD_SOCK`), or any byte stream in tests.
pub struct Client<S> {
    stream: S,
}

impl Client<UnixStream> {
    /// The socket greetd gives its greeter in `GREETD_SOCK`.
    pub fn from_env() -> io::Result<Client<UnixStream>> {
        let path = std::env::var_os("GREETD_SOCK")
            .filter(|p| !p.is_empty())
            .ok_or_else(|| io::Error::other("GREETD_SOCK is not set: not started by greetd"))?;
        Ok(Client::new(UnixStream::connect(path)?))
    }
}

impl<S: Read + Write> Client<S> {
    pub fn new(stream: S) -> Client<S> {
        Client { stream }
    }
}

impl<S: Read + Write> Greetd for Client<S> {
    fn request(&mut self, request: Request) -> io::Result<Response> {
        let mut body = serde_json::to_vec(&request).map_err(io::Error::other)?;
        drop(request);
        let written = write_frame(&mut self.stream, &body);
        sys::wipe(&mut body);
        written?;
        let body = read_frame(&mut self.stream)?;
        serde_json::from_slice(&body)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("greetd: {e}")))
    }
}

pub fn write_frame(w: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len()).map_err(io::Error::other)?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_ne_bytes());
    frame.extend_from_slice(body);
    let r = w.write_all(&frame).and_then(|()| w.flush());
    sys::wipe(&mut frame);
    r
}

pub fn read_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_ne_bytes(len) as usize;
    if len > MAX_RESPONSE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("greetd: a {len}-byte message"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(body)
}

/// Stands in for greetd in `hecate-greetd preview`: any answer logs in, and nothing starts.
pub struct Pretend;

impl Greetd for Pretend {
    fn request(&mut self, request: Request) -> io::Result<Response> {
        Ok(match &request {
            Request::CreateSession { .. } => Response::AuthMessage {
                auth_message_type: AuthMessageType::Secret,
                auth_message: "Password:".into(),
            },
            Request::PostAuthMessageResponse { .. }
            | Request::StartSession { .. }
            | Request::CancelSession => Response::Success,
        })
    }
}
