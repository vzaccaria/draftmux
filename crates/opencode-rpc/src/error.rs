use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A prompt is already in flight or the agent is running.
    Busy,
    /// opencode answered with an error, such as an unknown session.
    Rejected(String),
    /// opencode exited before answering.
    Exited,
    /// The server was stopped before answering.
    Stopped,
    /// opencode couldn't be started.
    Spawn(String),
    /// The server started but isn't usable: it printed no address in time,
    /// or its version isn't supported.
    Startup(String),
    /// The HTTP connection to the server failed.
    Connection(String),
    /// opencode didn't answer within the request timeout. It may still act
    /// on the request.
    Timeout,
    /// opencode's answer didn't have the expected shape.
    Protocol(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Busy => write!(f, "the agent is busy"),
            Error::Rejected(err) => write!(f, "{err}"),
            Error::Exited => write!(f, "opencode exited before answering"),
            Error::Stopped => write!(f, "opencode was stopped before answering"),
            Error::Spawn(err) => write!(f, "couldn't start opencode: {err}"),
            Error::Startup(err) => write!(f, "{err}"),
            Error::Connection(err) => write!(f, "couldn't reach opencode: {err}"),
            Error::Timeout => write!(f, "opencode didn't answer in time"),
            Error::Protocol(err) => write!(f, "unexpected answer from opencode: {err}"),
        }
    }
}

impl std::error::Error for Error {}
