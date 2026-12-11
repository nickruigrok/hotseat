//! The Seat's one way out: an HTTP proxy address on the Seat's loopback,
//! which the browser and other apps are told to use, carried byte for byte
//! to the host's egress proxy.
//!
//! The guest decides nothing here. Every connection an app opens to the
//! loopback address is joined to a new connection to the host's proxy
//! (a Unix socket bind-mounted into a gVisor sandbox, or the host's vsock
//! port in a microVM), which checks every request against the Seat's
//! policy. A Seat has no other network, so an app that ignores the proxy
//! settings reaches nothing.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{Semaphore, watch};

/// Connections apps may have open through the bridge at once, so they
/// can't take every file descriptor the guest has.
pub const MAX_CONNECTIONS: usize = 256;
/// Where apps reach the Seat itself, never through the proxy.
pub const NO_PROXY: &str = "localhost,127.0.0.1,::1";
/// How long to wait before accepting again after accepting failed, as when
/// the guest is out of file descriptors.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// How much each direction of a connection reads at once: few reads, and
/// few vsock exits, for a large download.
const BUFFER: usize = 64 * 1024;

/// Where the host's egress proxy listens for the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upstream {
    /// A Unix socket at this path, as gVisor bind-mounts it.
    Unix(PathBuf),
    /// This vsock port on the host, as a microVM reaches it.
    #[cfg(target_os = "linux")]
    Vsock(u32),
}

impl Upstream {
    /// A new connection to the host's proxy.
    async fn connect(&self) -> io::Result<UpstreamStream> {
        match self {
            Self::Unix(path) => UnixStream::connect(path).await.map(UpstreamStream::Unix),
            #[cfg(target_os = "linux")]
            Self::Vsock(port) => crate::vsock::connect_host(*port)
                .await
                .map(UpstreamStream::Vsock),
        }
    }
}

/// An open connection to the host's proxy.
enum UpstreamStream {
    Unix(UnixStream),
    #[cfg(target_os = "linux")]
    Vsock(crate::vsock::VsockStream),
}

/// The loopback proxy address, bound and not yet serving.
#[derive(Debug)]
pub struct Bridge {
    listener: std::net::TcpListener,
    upstream: Upstream,
    url: String,
}

impl Bridge {
    /// Binds a free port on `127.0.0.1` for apps to send their traffic to
    /// `upstream` through.
    ///
    /// # Errors
    ///
    /// When the port can't be bound, as when the loopback interface is
    /// down.
    pub fn bind(upstream: Upstream) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            upstream,
            url: format!("http://127.0.0.1:{port}"),
        })
    }

    /// The proxy's URL, `http://127.0.0.1:<port>`, as apps are given it.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Carries every connection apps open to the host's proxy, at most
    /// [`MAX_CONNECTIONS`] at once, until `shutdown` changes or closes;
    /// open connections are cut then too. Runs on the current Tokio
    /// runtime.
    ///
    /// # Errors
    ///
    /// When the listener can't be put on the runtime.
    pub async fn serve(self, mut shutdown: watch::Receiver<()>) -> io::Result<()> {
        let listener = TcpListener::from_std(self.listener)?;
        let upstream = Arc::new(self.upstream);
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let slot = tokio::select! {
                slot = Arc::clone(&slots).acquire_owned() => slot.map_err(io::Error::other)?,
                _ = shutdown.changed() => return Ok(()),
            };
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = shutdown.changed() => return Ok(()),
            };
            let client = match accepted {
                Ok((client, _)) => {
                    let _ = client.set_nodelay(true);
                    client
                }
                Err(error) => {
                    tracing::warn!(%error, "accepting an app's proxy connection failed");
                    tokio::select! {
                        () = tokio::time::sleep(ACCEPT_BACKOFF) => continue,
                        _ = shutdown.changed() => return Ok(()),
                    }
                }
            };
            let upstream = Arc::clone(&upstream);
            let mut stopped = shutdown.clone();
            tokio::spawn(async move {
                let _slot = slot;
                tokio::select! {
                    () = carry(client, &upstream) => {}
                    _ = stopped.changed() => {}
                }
            });
        }
    }
}

/// Joins an app's connection to a new one to the host's proxy until
/// either side closes. An app whose proxy can't be reached is hung up on.
async fn carry(mut client: TcpStream, upstream: &Upstream) {
    let joined = match upstream.connect().await {
        Ok(UpstreamStream::Unix(mut server)) => {
            tokio::io::copy_bidirectional_with_sizes(&mut client, &mut server, BUFFER, BUFFER).await
        }
        #[cfg(target_os = "linux")]
        Ok(UpstreamStream::Vsock(mut server)) => {
            tokio::io::copy_bidirectional_with_sizes(&mut client, &mut server, BUFFER, BUFFER).await
        }
        Err(error) => {
            tracing::warn!(%error, "the host's egress proxy can't be reached");
            return;
        }
    };
    if let Err(error) = joined {
        tracing::debug!(%error, "an app's proxy connection failed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    use super::*;

    /// How long anything may take.
    const TIMEOUT: Duration = Duration::from_secs(5);

    fn socket_path() -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        std::env::temp_dir().join(format!(
            "hs-egress-bridge-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// A stand-in for the host's proxy: answers each connection's first
    /// line with `upstream: <line>`, then echoes whatever else comes.
    fn proxy(path: &PathBuf) -> UnixListener {
        let _ = std::fs::remove_file(path);
        UnixListener::bind(path).expect("binds")
    }

    async fn serve_proxy(listener: UnixListener) {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut line = Vec::new();
                while !line.ends_with(b"\n") {
                    match stream.read_u8().await {
                        Ok(byte) => line.push(byte),
                        Err(_) => return,
                    }
                }
                let mut reply = b"upstream: ".to_vec();
                reply.extend_from_slice(&line);
                if stream.write_all(&reply).await.is_err() {
                    return;
                }
                let (mut read, mut write) = stream.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    }

    /// The bridge's address, from its URL.
    fn address(bridge: &Bridge) -> SocketAddr {
        bridge
            .url()
            .strip_prefix("http://")
            .expect("an http URL")
            .parse()
            .expect("an address")
    }

    async fn exchange(stream: &mut TcpStream, send: &[u8], expect: &[u8]) {
        stream.write_all(send).await.expect("writes");
        let mut got = vec![0; expect.len()];
        tokio::time::timeout(TIMEOUT, stream.read_exact(&mut got))
            .await
            .expect("answers in time")
            .expect("reads");
        assert_eq!(got, expect);
    }

    #[tokio::test]
    async fn apps_reach_the_hosts_proxy_through_loopback() {
        let path = socket_path();
        tokio::spawn(serve_proxy(proxy(&path)));
        let bridge = Bridge::bind(Upstream::Unix(path.clone())).expect("binds");
        let address = address(&bridge);
        assert!(address.ip().is_loopback(), "{address}");
        assert_ne!(address.port(), 0);
        let (stop, shutdown) = watch::channel(());
        let serving = tokio::spawn(bridge.serve(shutdown));

        // Concurrent connections, each its own way through, both ways.
        let mut first = TcpStream::connect(address).await.expect("connects");
        let mut second = TcpStream::connect(address).await.expect("connects");
        exchange(
            &mut first,
            b"CONNECT a.example:443 HTTP/1.1\n",
            b"upstream: CONNECT a.example:443 HTTP/1.1\n",
        )
        .await;
        exchange(
            &mut second,
            b"GET http://b.example/ HTTP/1.1\n",
            b"upstream: GET http://b.example/ HTTP/1.1\n",
        )
        .await;
        exchange(&mut first, b"tls bytes", b"tls bytes").await;
        exchange(&mut second, b"more", b"more").await;

        // An app that closes its end closes the way through.
        second.shutdown().await.expect("closes");
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(TIMEOUT, second.read_to_end(&mut rest)).await;
        assert!(matches!(closed, Ok(Ok(0))), "{closed:?}");

        // Shutting down stops the bridge and cuts what is open.
        drop(stop);
        tokio::time::timeout(TIMEOUT, serving)
            .await
            .expect("stops in time")
            .expect("no panic")
            .expect("stops cleanly");
        let mut rest = Vec::new();
        let cut = tokio::time::timeout(TIMEOUT, first.read_to_end(&mut rest)).await;
        assert!(matches!(cut, Ok(Ok(0) | Err(_))), "{cut:?}");
        assert!(
            TcpStream::connect(address).await.is_err(),
            "nothing listens"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_app_is_hung_up_on_while_the_hosts_proxy_is_away() {
        let path = socket_path();
        let _ = std::fs::remove_file(&path);
        let bridge = Bridge::bind(Upstream::Unix(path.clone())).expect("binds");
        let address = address(&bridge);
        let (_stop, shutdown) = watch::channel(());
        tokio::spawn(bridge.serve(shutdown));

        let mut refused = TcpStream::connect(address).await.expect("connects");
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(TIMEOUT, refused.read_to_end(&mut rest)).await;
        assert!(matches!(closed, Ok(Ok(0) | Err(_))), "{closed:?}");

        // The bridge keeps serving, and reaches the proxy once it is back.
        tokio::spawn(serve_proxy(proxy(&path)));
        let mut client = TcpStream::connect(address).await.expect("connects");
        exchange(&mut client, b"hello\n", b"upstream: hello\n").await;
        let _ = std::fs::remove_file(&path);
    }
}
