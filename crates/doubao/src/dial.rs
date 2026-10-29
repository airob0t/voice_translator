use std::time::Duration;
use tokio::time::sleep;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        client::IntoClientRequest,
        http::{HeaderMap, StatusCode},
    },
    MaybeTlsStream, WebSocketStream,
};
use tracing::warn;

use crate::{error::DoubaoError, DEFAULT_RESOURCE_ID};

/// Auth headers + connection bookkeeping for a single dial.
pub struct DialParams<'a> {
    pub host: &'a str,
    pub endpoint: &'a str,
    pub app_id: &'a str,
    pub app_key: &'a str,
    pub connection_id: &'a str,
}

const RETRY_MAX_ATTEMPTS: u32 = 3;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(200);

pub type DoubaoStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Dial with linear-backoff retry. Mirrors `common.go::dial` semantics:
/// 503 with empty or "connection guard temporarily unavailable" body, and
/// network timeouts, are retried up to 3 times.
pub async fn dial(params: DialParams<'_>) -> Result<DoubaoStream, DoubaoError> {
    install_default_crypto_provider();

    let url = format!(
        "{}/{}",
        params.host.trim_end_matches('/'),
        params.endpoint.trim_start_matches('/')
    );

    let mut last_err: Option<DoubaoError> = None;

    for attempt in 1..=RETRY_MAX_ATTEMPTS {
        let mut req = url
            .as_str()
            .into_client_request()
            .map_err(|e| DoubaoError::Dial(format!("build request: {e}")))?;
        apply_auth_headers(req.headers_mut(), &params)?;
        match connect_async(req).await {
            Ok((ws, _resp)) => return Ok(ws),
            Err(err) => {
                let retryable = is_retryable(&err);
                last_err = Some(DoubaoError::Dial(format!("{err}")));
                if retryable && attempt < RETRY_MAX_ATTEMPTS {
                    warn!(
                        attempt,
                        max = RETRY_MAX_ATTEMPTS,
                        error = %err,
                        "dial transient failure, retrying"
                    );
                    sleep(RETRY_BASE_DELAY * attempt).await;
                    continue;
                }
                break;
            }
        }
    }

    Err(last_err.unwrap_or_else(|| DoubaoError::Dial("retry exhausted".into())))
}

fn apply_auth_headers(headers: &mut HeaderMap, params: &DialParams<'_>) -> Result<(), DoubaoError> {
    headers.insert(
        "X-Api-App-Id",
        params
            .app_id
            .parse()
            .map_err(|e| DoubaoError::Dial(format!("invalid app id: {e}")))?,
    );
    headers.insert(
        "X-Api-Access-Key",
        params
            .app_key
            .parse()
            .map_err(|e| DoubaoError::Dial(format!("invalid app key: {e}")))?,
    );
    headers.insert(
        "X-Api-Resource-Id",
        DEFAULT_RESOURCE_ID
            .parse()
            .map_err(|e| DoubaoError::Dial(format!("invalid resource id: {e}")))?,
    );
    headers.insert(
        "X-Api-Connect-Id",
        params
            .connection_id
            .parse()
            .map_err(|e| DoubaoError::Dial(format!("invalid connection id: {e}")))?,
    );
    Ok(())
}

fn install_default_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn is_retryable(err: &tokio_tungstenite::tungstenite::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error as E;
    match err {
        E::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
        ),
        E::Http(resp) if resp.status() == StatusCode::SERVICE_UNAVAILABLE => {
            let body_text = resp
                .body()
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).to_ascii_lowercase())
                .unwrap_or_default();
            let trimmed = body_text.trim();
            trimmed.is_empty()
                || trimmed == "empty response body"
                || trimmed.contains("connection guard temporarily unavailable")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http::Response;

    fn timeout_io() -> tokio_tungstenite::tungstenite::Error {
        tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timeout",
        ))
    }

    fn http_with(status: StatusCode, body: Option<&[u8]>) -> tokio_tungstenite::tungstenite::Error {
        let b = Response::builder().status(status);
        let resp = b
            .body(body.map(|b| b.to_vec()))
            .expect("build http response");
        tokio_tungstenite::tungstenite::Error::Http(resp)
    }

    #[test]
    fn auth_headers_use_app_credentials_and_fixed_resource_id() {
        let params = DialParams {
            host: "wss://openspeech.bytedance.com",
            endpoint: "api/v4/ast/v2/translate",
            app_id: "test-app-id",
            app_key: "test-app-key",
            connection_id: "test-connection-id",
        };
        let mut headers = HeaderMap::new();
        apply_auth_headers(&mut headers, &params).unwrap();

        assert_eq!(headers["X-Api-App-Id"], "test-app-id");
        assert_eq!(headers["X-Api-Access-Key"], "test-app-key");
        assert_eq!(headers["X-Api-Resource-Id"], "volc.service_type.10053");
        assert_eq!(headers["X-Api-Connect-Id"], "test-connection-id");
        assert!(!headers.contains_key("X-Api-Key"));
    }

    #[test]
    fn timeout_is_retryable() {
        assert!(is_retryable(&timeout_io()));
    }

    #[test]
    fn installs_rustls_provider_before_dialing() {
        install_default_crypto_provider();
    }

    #[test]
    fn http_503_empty_body_is_retryable() {
        assert!(is_retryable(&http_with(
            StatusCode::SERVICE_UNAVAILABLE,
            None
        )));
    }

    #[test]
    fn http_503_with_guard_message_is_retryable() {
        assert!(is_retryable(&http_with(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(b"connection guard temporarily unavailable")
        )));
    }

    #[test]
    fn http_503_with_other_body_is_not_retryable() {
        assert!(!is_retryable(&http_with(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(b"permission denied")
        )));
    }

    #[test]
    fn http_401_is_not_retryable() {
        assert!(!is_retryable(&http_with(StatusCode::UNAUTHORIZED, None)));
    }
}
