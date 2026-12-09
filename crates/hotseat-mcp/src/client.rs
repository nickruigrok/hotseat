//! A plain HTTP/1.1 client for one host's Seat API.

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use hotseat_proto::SecretString;
use http_body_util::{BodyExt, Full, Limited};
use hyper::http::uri::Authority;
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::Value;

/// The host a client talks to when told no other.
pub const DEFAULT_HOST: &str = "http://127.0.0.1:7420";
/// How long the host has to answer one request: past the longest wait
/// and accessibility read, with room for a file.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// The largest answer read: a file of `MAX_FILE_BYTES`, or a screenshot,
/// with room to spare.
const MAX_RESPONSE_LEN: usize = 16 * 1024 * 1024;

/// Why a request got no answer from the host.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The host's address isn't one the client can reach.
    #[error(
        "--host {0} must be http://host:port, with no user, path, query or fragment; reach a TLS \
         host through a tunnel"
    )]
    InvalidHost(String),
    /// The host didn't answer.
    #[error("couldn't reach the host at {host}: {reason}")]
    Unreachable {
        /// The host's address.
        host: String,
        /// What went wrong.
        reason: String,
    },
}

/// What a request carries.
#[derive(Debug)]
pub enum Body {
    /// Nothing.
    Empty,
    /// A JSON document.
    Json(Value),
    /// Bytes, as they are.
    Bytes(Bytes),
}

/// The host's answer.
#[derive(Debug)]
pub struct Answer {
    /// Its status.
    pub status: StatusCode,
    /// Its `Content-Type`, if it names one.
    pub content_type: Option<String>,
    /// Its body.
    pub body: Bytes,
}

/// A client for one host, sending each request on a new connection. Its
/// `Debug` never shows the API key.
#[derive(Clone)]
pub struct HostClient {
    /// `http://host:port`.
    base: String,
    /// `host:port`.
    authority: String,
    api_key: Option<String>,
}

impl fmt::Debug for HostClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostClient")
            .field("base", &self.base)
            .field("authority", &self.authority)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|_| SecretString::REDACTED),
            )
            .finish()
    }
}

impl HostClient {
    /// A client for the host at `host`, an `http://host:port` address,
    /// bearing `api_key` when given.
    ///
    /// # Errors
    ///
    /// [`ClientError::InvalidHost`] for any other address.
    pub fn new(host: &str, api_key: Option<String>) -> Result<Self, ClientError> {
        let base = host.trim_end_matches('/');
        let invalid = || ClientError::InvalidHost(base.to_owned());
        let authority = base.strip_prefix("http://").ok_or_else(invalid)?;
        if authority.contains(['/', '@', '?', '#']) || authority.contains(char::is_whitespace) {
            return Err(invalid());
        }
        let parsed: Authority = authority.parse().map_err(|_| invalid())?;
        if parsed.host().is_empty() {
            return Err(invalid());
        }
        let port = if parsed.as_str().len() == parsed.host().len() {
            80
        } else {
            parsed.port_u16().ok_or_else(invalid)?
        };
        Ok(Self {
            base: base.to_owned(),
            authority: format!("{}:{port}", parsed.host()),
            api_key: api_key.filter(|key| !key.is_empty()),
        })
    }

    fn unreachable(&self, reason: &impl ToString) -> ClientError {
        ClientError::Unreachable {
            host: self.base.clone(),
            reason: reason.to_string(),
        }
    }

    /// Sends one request to `path` and reads the answer, an error answer
    /// too.
    ///
    /// # Errors
    ///
    /// [`ClientError::Unreachable`] when the host doesn't answer within
    /// a minute, or answers with more than 16 MiB.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: Body,
    ) -> Result<Answer, ClientError> {
        tokio::time::timeout(REQUEST_TIMEOUT, self.exchange(method, path, body))
            .await
            .map_err(|_| {
                self.unreachable(&format!(
                    "no answer within {} seconds",
                    REQUEST_TIMEOUT.as_secs()
                ))
            })?
    }

    async fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Body,
    ) -> Result<Answer, ClientError> {
        let stream = tokio::net::TcpStream::connect(&self.authority)
            .await
            .map_err(|error| self.unreachable(&error))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| self.unreachable(&error))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, &self.authority);
        if let Some(key) = &self.api_key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let (content_type, body) = match body {
            Body::Empty => (None, Bytes::new()),
            Body::Json(json) => (Some("application/json"), Bytes::from(json.to_string())),
            Body::Bytes(bytes) => (Some("application/octet-stream"), bytes),
        };
        if let Some(content_type) = content_type {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        let request = request
            .body(Full::new(body))
            .map_err(|error| self.unreachable(&error))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| self.unreachable(&error))?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = Limited::new(response.into_body(), MAX_RESPONSE_LEN)
            .collect()
            .await
            .map_err(|error| self.unreachable(&error))?
            .to_bytes();
        Ok(Answer {
            status,
            content_type,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_hosts_are_accepted_with_their_port() {
        for (host, authority) in [
            ("http://127.0.0.1:7420", "127.0.0.1:7420"),
            ("http://seats.internal/", "seats.internal:80"),
            ("http://[::1]:8080", "[::1]:8080"),
        ] {
            let client = HostClient::new(host, None).expect("valid");
            assert_eq!(client.authority, authority, "{host}");
        }
    }

    #[test]
    fn other_hosts_are_refused() {
        for host in [
            "https://seats.example.com",
            "127.0.0.1:7420",
            "http://",
            "http://user@host",
            "http://host/path",
            "http://host:port",
            "http://host:",
            "http://host?q",
        ] {
            assert!(
                matches!(
                    HostClient::new(host, None),
                    Err(ClientError::InvalidHost(_))
                ),
                "{host}"
            );
        }
    }

    #[test]
    fn debug_never_shows_the_api_key() {
        let client =
            HostClient::new(DEFAULT_HOST, Some("hs_live_s3cr3t".to_owned())).expect("valid");
        let debug = format!("{client:?}");
        assert!(!debug.contains("hs_live_s3cr3t"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        let server = crate::Server::new(client, None);
        let debug = format!("{server:?}");
        assert!(!debug.contains("hs_live_s3cr3t"), "{debug}");
        let keyless = HostClient::new(DEFAULT_HOST, None).expect("valid");
        assert!(format!("{keyless:?}").contains("api_key: None"));
    }

    #[test]
    fn an_empty_api_key_is_no_key() {
        let client = HostClient::new(DEFAULT_HOST, Some(String::new())).expect("valid");
        assert_eq!(client.api_key, None);
    }
}
