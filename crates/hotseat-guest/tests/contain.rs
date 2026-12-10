//! Integration tests for `hotseat-guest _app-host` (Linux only).

#[cfg(target_os = "linux")]
mod linux {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use hotseat_guest::contain::{APP_HOST, MAX_MESSAGE, Reply, SpawnRequest, decode, encode};
    use rustix::net::sockopt::{Timeout, set_socket_timeout};
    use rustix::net::{
        AddressFamily, RecvFlags, SendFlags, Shutdown, SocketFlags, SocketType, recv, send,
        shutdown, socketpair,
    };

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn recv_reply(socket: &std::os::fd::OwnedFd) -> Result<Reply, Box<dyn Error>> {
        let mut buf = vec![0u8; MAX_MESSAGE + 1];
        let (len, _) = recv(socket, &mut buf[..], RecvFlags::empty())?;
        assert!(len > 0, "unexpected EOF from _app-host");
        Ok(decode(&buf[..len])?)
    }

    #[test]
    fn app_host_binary_speaks_seqpacket_and_contains_when_root() -> Result<(), Box<dyn Error>> {
        let (host_end, child_end) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        set_socket_timeout(&host_end, Timeout::Recv, Some(TIMEOUT))?;
        set_socket_timeout(&host_end, Timeout::Send, Some(TIMEOUT))?;

        let mut child = Command::new(env!("CARGO_BIN_EXE_hotseat-guest"))
            .arg(APP_HOST)
            .env_clear()
            .stdin(Stdio::from(child_end))
            .stdout(Stdio::null())
            .spawn()?;

        let first = recv_reply(&host_end)?;
        if !rustix::process::getuid().is_root() {
            assert!(
                matches!(first, Reply::Failed(ref msg) if msg.contains("root")),
                "non-root _app-host should fail cleanly, got {first:?}"
            );
            let status = child.wait()?;
            assert!(!status.success());
            return Ok(());
        }

        assert_eq!(first, Reply::Ready, "root _app-host should become ready");

        let marker = format!("/tmp/hotseat-contain-int-{}", std::process::id());
        let overlay_file = format!("/etc/hotseat-contain-int-{}", std::process::id());
        let _ = fs::remove_file(&marker);
        let _ = fs::remove_file(&overlay_file);

        let script = format!(
            "printf 'ok\\n' > {overlay_file} && \
             cat /proc/1/comm > {marker}.tmp && \
             grep -E '^(NoNewPrivs|Seccomp):' /proc/self/status >> {marker}.tmp && \
             mv {marker}.tmp {marker}"
        );
        let request = SpawnRequest {
            program: OsString::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            env: vec![(
                OsString::from("PATH"),
                OsString::from("/usr/sbin:/usr/bin:/sbin:/bin"),
            )],
            cwd: Some("/tmp".into()),
            uid: None,
            gid: None,
        };
        let encoded = encode(&request)?;
        send(&host_end, &encoded, SendFlags::NOSIGNAL)?;
        assert_eq!(recv_reply(&host_end)?, Reply::Started);

        let deadline = Instant::now() + TIMEOUT;
        let report = loop {
            if let Ok(text) = fs::read_to_string(&marker) {
                break text;
            }
            assert!(
                Instant::now() < deadline,
                "container app never wrote report"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = fs::remove_file(&marker);

        assert!(
            report.lines().next() == Some("hotseat-guest"),
            "container PID 1 should be hotseat-guest, got:\n{report}"
        );
        assert!(
            report.lines().any(|line| line == "NoNewPrivs:\t0"),
            "container apps keep NoNewPrivs=0 for sudo, got:\n{report}"
        );
        assert!(
            report.lines().any(|line| line == "Seccomp:\t2"),
            "container apps must run with seccomp filter active, got:\n{report}"
        );
        assert!(
            !Path::new(&overlay_file).exists(),
            "writes inside container /etc overlay must not leak to root mount namespace"
        );

        let _ = shutdown(&host_end, Shutdown::Both);
        drop(host_end);
        let status = child.wait()?;
        assert!(status.success(), "_app-host exited with {status}");
        Ok(())
    }
}
