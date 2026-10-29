use thiserror::Error;
use tokio_tungstenite::tungstenite;

#[derive(Debug, Error)]
pub enum DoubaoError {
    #[error("dial failed: {0}")]
    Dial(String),

    #[error("websocket error: {0}")]
    Ws(#[from] tungstenite::Error),

    #[error("protobuf encode error: {0}")]
    Encode(#[from] prost::EncodeError),

    #[error("protobuf decode error: {0}")]
    Decode(#[from] prost::DecodeError),

    #[error("unexpected websocket message type")]
    UnexpectedFrame,

    #[error("unexpected start-session response: event={event} ({name})")]
    UnexpectedStartAck { event: i32, name: String },

    #[error("upstream session failed: code={code} message={message}")]
    SessionFailed { code: i32, message: String },

    #[error("upstream closed normally")]
    NormalClose,

    #[error("operation cancelled")]
    Cancelled,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl DoubaoError {
    /// Mirrors Go `shouldSuppressV4SendError`: ctx-cancelled, normal close
    /// codes, and bytes-after-close errors are non-actionable teardown noise.
    pub fn is_normal_teardown(&self) -> bool {
        match self {
            DoubaoError::Cancelled | DoubaoError::NormalClose => true,
            DoubaoError::Ws(ws_err) => is_normal_ws_close(ws_err),
            DoubaoError::Io(io_err) => matches!(
                io_err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::UnexpectedEof
            ),
            _ => false,
        }
    }
}

fn is_normal_ws_close(err: &tungstenite::Error) -> bool {
    use tungstenite::error::ProtocolError;
    use tungstenite::Error as E;
    matches!(
        err,
        E::ConnectionClosed
            | E::AlreadyClosed
            | E::Protocol(ProtocolError::ResetWithoutClosingHandshake)
            | E::Protocol(ProtocolError::SendAfterClosing)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_is_normal_teardown() {
        assert!(DoubaoError::Cancelled.is_normal_teardown());
        assert!(DoubaoError::NormalClose.is_normal_teardown());
    }

    #[test]
    fn session_failure_is_not_teardown() {
        let e = DoubaoError::SessionFailed {
            code: 11200,
            message: "denied".into(),
        };
        assert!(!e.is_normal_teardown());
    }

    #[test]
    fn ws_already_closed_is_teardown() {
        assert!(DoubaoError::Ws(tungstenite::Error::ConnectionClosed).is_normal_teardown());
        assert!(DoubaoError::Ws(tungstenite::Error::AlreadyClosed).is_normal_teardown());
    }

    #[test]
    fn broken_pipe_is_teardown() {
        let io = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "x");
        assert!(DoubaoError::Io(io).is_normal_teardown());
    }
}
