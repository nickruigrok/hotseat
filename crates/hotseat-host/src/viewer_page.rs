//! The viewer page `hotseat up` and `hotseat open` open: one HTML file
//! with its script and style inline and nothing from elsewhere, under a
//! Content Security Policy that allows exactly those and the Seat's stream.

use std::sync::LazyLock;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

const PAGE: &str = include_str!("viewer_page.html");

/// What the page's inline element `tag` holds.
fn inline_body(tag: &str) -> &'static str {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    PAGE.split_once(&open)
        .and_then(|(_, rest)| rest.split_once(&close))
        .map_or("", |(body, _)| body)
}

/// The `sha256-…` CSP source of the page's inline element `tag`.
fn inline_hash(tag: &str) -> String {
    format!(
        "'sha256-{}'",
        STANDARD.encode(Sha256::digest(inline_body(tag).as_bytes()))
    )
}

static SCRIPT_SOURCE: LazyLock<String> = LazyLock::new(|| inline_hash("script"));
static STYLE_SOURCE: LazyLock<String> = LazyLock::new(|| inline_hash("style"));

/// The page, for a request to `host` (already checked to be a plain
/// authority), whose stream it may connect to.
pub(crate) fn page(host: Option<&str>) -> Response {
    let stream = host.map_or_else(String::new, |host| format!(" ws://{host} wss://{host}"));
    let policy = format!(
        "default-src 'none'; script-src {script}; style-src {style}; connect-src 'self'{stream}; \
         img-src data: blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        script = *SCRIPT_SOURCE,
        style = *STYLE_SOURCE,
    );
    // Without its policy the page isn't served at all.
    let Ok(policy) = HeaderValue::from_str(&policy) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CONTENT_SECURITY_POLICY, policy),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        PAGE,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_allows_the_pages_own_script_and_style() {
        for tag in ["script", "style"] {
            assert!(!inline_body(tag).trim().is_empty(), "the page has no {tag}");
        }
        let nothing = format!("'sha256-{}'", STANDARD.encode(Sha256::digest(b"")));
        for source in [&*SCRIPT_SOURCE, &*STYLE_SOURCE] {
            assert!(source.starts_with("'sha256-"), "{source}");
            assert_ne!(*source, nothing);
        }
    }
}
