//! A stand-in for the browser's `DevTools` on the loopback: `/json/list` and
//! `/json/version` over HTTP, and targets over WebSocket that answer every
//! command after an event of their own.
//!
//! - `Fake.fail` answers with a CDP error.
//! - `Fake.close` closes the WebSocket instead of answering.
//! - `Fake.stall` stops reading the WebSocket, as a browser that fell
//!   behind, and never answers.
//! - `Fake.flood` answers with [`FLOOD_BYTES`] of control characters,
//!   within a CDP message's limit until escaped as JSON.
//! - Anything else answers `{ target, method, params }`.
//!
//! Like the browser's own HTTP server, it keeps a connection open after an
//! HTTP answer, whatever the request asks, until the client goes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

/// The size of `Fake.flood`'s answer: just under a CDP message's 4 MiB,
/// six times that once escaped.
pub(crate) const FLOOD_BYTES: usize = 4 * 1024 * 1024 - 1024;

/// The fake, listening on `127.0.0.1:port` until dropped.
#[derive(Debug)]
pub(crate) struct FakeCdp {
    pub(crate) port: u16,
    sockets: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeCdp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A page target in `/json/list`, at its proper `DevTools` address.
pub(crate) fn page(port: u16, id: &str) -> Value {
    json!({
        "id": id,
        "type": "page",
        "url": "about:blank",
        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{id}"),
    })
}

impl FakeCdp {
    /// Listens on a free port; `targets` makes `/json/list` for it.
    pub(crate) async fn start(targets: impl FnOnce(u16) -> Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let port = listener.local_addr().expect("address").port();
        let list = targets(port).to_string();
        let version = json!({
            "Browser": "Fake/1.0",
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/fake"),
        })
        .to_string();
        let sockets = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&sockets);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(
                    stream,
                    list.clone(),
                    version.clone(),
                    Arc::clone(&counted),
                ));
            }
        });
        Self {
            port,
            sockets,
            task,
        }
    }

    /// How many sockets were opened to it.
    pub(crate) fn sockets(&self) -> usize {
        self.sockets.load(Ordering::SeqCst)
    }
}

async fn serve(mut stream: TcpStream, list: String, version: String, sockets: Arc<AtomicUsize>) {
    let mut head = vec![0; 4096];
    let path = loop {
        let Ok(peeked) = stream.peek(&mut head).await else {
            return;
        };
        if peeked == 0 {
            return;
        }
        if let Some(end) = head[..peeked].windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&head[..end]).into_owned();
            break head.split(' ').nth(1).unwrap_or_default().to_owned();
        }
        tokio::task::yield_now().await;
    };
    let body = match path.as_str() {
        "/json/list" => Some(list),
        "/json/version" => Some(version),
        _ => None,
    };
    if let Some(body) = body {
        let mut request = vec![0; 4096];
        let _ = stream.read(&mut request).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        if stream.write_all(response.as_bytes()).await.is_ok() {
            let mut rest = [0; 256];
            while matches!(stream.read(&mut rest).await, Ok(read) if read > 0) {}
        }
        return;
    }
    let target = path.rsplit('/').next().unwrap_or_default().to_owned();
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    sockets.fetch_add(1, Ordering::SeqCst);
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(text.as_str()).expect("JSON");
        let id = request["id"].clone();
        let method = request["method"].as_str().unwrap_or_default().to_owned();
        if method == "Fake.close" {
            let _ = socket.close(None).await;
            return;
        }
        if method == "Fake.stall" {
            std::future::pending::<()>().await;
        }
        if method == "Fake.flood" {
            let flood = "\u{1}".repeat(FLOOD_BYTES);
            let _ = socket.send(Message::text(flood)).await;
            continue;
        }
        let event = json!({ "method": "Fake.event", "params": { "target": target } });
        let _ = socket.send(Message::text(event.to_string())).await;
        let reply = if method == "Fake.fail" {
            json!({ "id": id, "error": { "code": -32601, "message": "no such method" } })
        } else {
            let mut result = json!({ "target": target, "method": method });
            if let Some(params) = request.get("params") {
                result["params"] = params.clone();
            }
            json!({ "id": id, "result": result })
        };
        let _ = socket.send(Message::text(reply.to_string())).await;
    }
}
