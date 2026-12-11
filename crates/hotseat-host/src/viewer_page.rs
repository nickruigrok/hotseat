//! The viewer page `hotseat up` and `hotseat open` open: one HTML file
//! with its script and style inline, under a Content Security Policy that
//! allows exactly those, the Seat's stream, and the audio worklet the host
//! serves beside it. Its script is `@hotseat/viewer`'s host page, built
//! into `viewer_page.js` by the package's build and committed, as is the
//! worklet, `audio_worklet.js`.

use std::sync::LazyLock;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

const TEMPLATE: &str = include_str!("viewer_page.html");
const SCRIPT: &str = include_str!("viewer_page.js");
const AUDIO_WORKLET: &str = include_str!("audio_worklet.js");

// The script goes in as it is, so nothing in it may end its element or
// open an HTML comment there; the template has the one `<script>` it fills,
// holding only `/*__VIEWER_SCRIPT__*/`.
const _: () = assert!(occurrences(SCRIPT.as_bytes(), b"</script") == 0);
const _: () = assert!(occurrences(SCRIPT.as_bytes(), b"<!--") == 0);
const _: () = assert!(occurrences(TEMPLATE.as_bytes(), b"<script") == 1);
const _: () = assert!(occurrences(TEMPLATE.as_bytes(), b"<script>") == 1);
const _: () = assert!(occurrences(TEMPLATE.as_bytes(), b"</script>") == 1);
const _: () = assert!(occurrences(TEMPLATE.as_bytes(), b"/*__viewer_script__*/") == 1);

/// How many times `needle`, lowercase, is in `text`, ASCII case aside.
const fn occurrences(text: &[u8], needle: &[u8]) -> usize {
    let mut found = 0;
    let mut start = 0;
    while start + needle.len() <= text.len() {
        let mut at = 0;
        while at < needle.len() && text[start + at].to_ascii_lowercase() == needle[at] {
            at += 1;
        }
        if at == needle.len() {
            found += 1;
        }
        start += 1;
    }
    found
}

/// The template with its `<script>` holding the script, exactly.
static PAGE: LazyLock<String> = LazyLock::new(|| {
    let (head, rest) = TEMPLATE.split_once("<script>").unwrap_or((TEMPLATE, ""));
    let (_, tail) = rest.split_once("</script>").unwrap_or(("", rest));
    format!("{head}<script>{SCRIPT}</script>{tail}")
});

/// The `sha256-…` CSP source of an inline element holding `body`.
fn inline_hash(body: &str) -> String {
    format!(
        "'sha256-{}'",
        STANDARD.encode(Sha256::digest(body.as_bytes()))
    )
}

/// What the template's inline `<style>` holds.
fn style() -> &'static str {
    TEMPLATE
        .split_once("<style>")
        .and_then(|(_, rest)| rest.split_once("</style>"))
        .map_or("", |(body, _)| body)
}

static SCRIPT_SOURCE: LazyLock<String> = LazyLock::new(|| inline_hash(SCRIPT));
static STYLE_SOURCE: LazyLock<String> = LazyLock::new(|| inline_hash(style()));

/// The page, for a request to `host` (already checked to be a plain
/// authority), whose stream it may connect to.
pub(crate) fn page(host: Option<&str>) -> Response {
    let stream = host.map_or_else(String::new, |host| format!(" ws://{host} wss://{host}"));
    let policy = format!(
        "default-src 'none'; script-src {script} 'self'; style-src {style}; \
         connect-src 'self'{stream}; \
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
        PAGE.as_str(),
    )
        .into_response()
}

/// The audio worklet's module, which the page loads from its own origin
/// as its policy allows.
pub(crate) fn audio_worklet() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        AUDIO_WORKLET,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The served page's inline element `tag`, and the CSP source that
    /// allows it.
    fn inline(page: &str, tag: &str) -> (String, String) {
        let (_, rest) = page.split_once(&format!("<{tag}>")).expect("opens");
        let (inline, _) = rest.split_once(&format!("</{tag}>")).expect("closes");
        assert!(!inline.trim().is_empty(), "the page has no {tag}");
        (inline.to_owned(), inline_hash(inline))
    }

    #[tokio::test]
    async fn the_policy_allows_the_pages_own_script_and_style() {
        let response = page(Some("seat.test"));
        let policy = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|policy| policy.to_str().ok())
            .expect("a policy")
            .to_owned();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let page = std::str::from_utf8(&body).expect("utf-8");
        let (script, script_source) = inline(page, "script");
        assert_eq!(script, SCRIPT, "the script goes in whole");
        let (_, style_source) = inline(page, "style");
        // Scripts: the page's own and, from its origin, the audio worklet,
        // and nothing else: no `blob:`, other inline code or `eval`.
        assert!(
            policy.contains(&format!("; script-src {script_source} 'self'; ")),
            "{policy}"
        );
        assert!(
            policy.contains(&format!("; style-src {style_source}; ")),
            "{policy}"
        );
        assert!(policy.contains("connect-src 'self' ws://seat.test wss://seat.test;"));
    }

    #[tokio::test]
    async fn the_audio_worklet_is_served_as_a_script_of_its_own() {
        let response = audio_worklet();
        let headers = response.headers();
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let module = std::str::from_utf8(&body).expect("utf-8");
        assert!(module.contains("registerProcessor("), "{module}");
        assert!(module.contains("hotseat-audio"), "{module}");
    }
}
