//! A bad bearer is logged at warn once per [`AUTH_FAIL_INTERVAL`] per address
//! (hub-ops F3: failed bearers on `/mcp` were one warn line each,
//! unthrottled, and the line named no peer); every one is answered 401, so a
//! client never reads a dead token as a busy hub.

use super::*;
use std::net::Ipv4Addr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn serve_test_app() -> std::net::SocketAddr {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let app = test_app(store, "s3cret", crate::agent::ws::AgentWsState::disabled());
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    addr
}

/// The status line of `POST /mcp` with `bearer`, optionally behind a proxy
/// that appended `forwarded` as the client's address.
async fn status_of(addr: std::net::SocketAddr, bearer: &str, forwarded: Option<&str>) -> String {
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {bearer}\r\n\
         Accept: application/json, text/event-stream\r\nContent-Type: application/json\r\n\
         Content-Length: 2\r\nConnection: close\r\n"
    );
    if let Some(ip) = forwarded {
        req.push_str(&format!("X-Forwarded-For: {ip}\r\n"));
    }
    req.push_str("\r\n{}");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        s.read_to_end(&mut buf),
    )
    .await;
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn a_repeated_bad_bearer_is_still_401() {
    let addr = serve_test_app().await;
    assert!(
        status_of(addr, "wrong", None).await.contains("401"),
        "the first failure is a plain 401"
    );
    assert!(
        status_of(addr, "wrong", None).await.contains("401"),
        "the repeat inside AUTH_FAIL_INTERVAL too: only its log line is throttled"
    );
    assert!(
        status_of(addr, "s3cret", None).await.contains("200"),
        "a valid bearer is never throttled — successes do not touch the bucket"
    );
    assert!(
        status_of(addr, "wrong", Some("203.0.113.9"))
            .await
            .contains("401"),
        "a different client behind the same loopback proxy has its own bucket"
    );
    tokio::time::sleep(AUTH_FAIL_INTERVAL + std::time::Duration::from_millis(50)).await;
    assert!(
        status_of(addr, "wrong", None).await.contains("401"),
        "the bucket refills after the interval"
    );
}

/// The status line of the response to `head` + `body` written as-is to `/mcp`.
///
/// The body is written while the response is read, not before: the hub
/// answers 413 and closes with the rest of an oversized body unread, and a
/// client still blocked in its write would miss an answer that is followed
/// by a reset.
async fn raw_status(addr: std::net::SocketAddr, head: &str, body: &[u8]) -> String {
    let s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut rd, mut wr) = s.into_split();
    let mut out = head.as_bytes().to_vec();
    out.extend_from_slice(body);
    // The hub may answer and close before the whole body is written.
    let writer = tokio::spawn(async move {
        let _ = wr.write_all(&out).await;
        wr
    });
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut chunk = [0u8; 1024];
        while !buf.windows(2).any(|w| w == b"\r\n") {
            match rd.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await;
    writer.abort();
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}

/// `/mcp` refuses a body over `MCP_BODY_MAX` with 413, whether it declares
/// its length or streams it chunked, and still serves one under the cap.
#[tokio::test]
async fn an_oversized_mcp_body_is_413() {
    let addr = serve_test_app().await;
    let head = |len: usize| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer s3cret\r\n\
             Content-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
        )
    };
    let declared = raw_status(addr, &head(MCP_BODY_MAX + 1), b"").await;
    assert!(
        declared.contains("413"),
        "declared length over the cap: {declared}"
    );

    let chunk = vec![b'x'; 1024 * 1024];
    let mut chunked = Vec::new();
    for _ in 0..(MCP_BODY_MAX / chunk.len() + 1) {
        chunked.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        chunked.extend_from_slice(&chunk);
        chunked.extend_from_slice(b"\r\n");
    }
    chunked.extend_from_slice(b"0\r\n\r\n");
    let streamed = raw_status(
        addr,
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer s3cret\r\n\
         Content-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        &chunked,
    )
    .await;
    // On Windows, closing a socket with unread data in its receive buffer is
    // an abortive close that discards the 413 still in the send buffer, so a
    // client streaming past the cap sees the connection reset instead. Either
    // way the body was refused; what must never come back is a 2xx.
    assert!(
        streamed.contains("413") || (cfg!(windows) && streamed.is_empty()),
        "chunked body over the cap: {streamed}"
    );

    let ok = raw_status(addr, &head(2), b"{}").await;
    assert!(
        ok.contains("200"),
        "a body under the cap still reaches /mcp: {ok}"
    );
}

/// Review w45-5: an expired device's refusal is logged at info once per
/// device per interval, however fast it polls.
#[test]
fn an_expired_device_is_logged_once_per_interval() {
    let mut last = std::collections::HashMap::new();
    assert!(expired_log_due_in(&mut last, 7, 1_000));
    assert!(!expired_log_due_in(&mut last, 7, 1_001));
    assert!(!expired_log_due_in(
        &mut last,
        7,
        1_000 + EXPIRED_LOG_EVERY_SECS - 1
    ));
    // Another device has its own line.
    assert!(expired_log_due_in(&mut last, 8, 1_001));
    assert!(expired_log_due_in(
        &mut last,
        7,
        1_000 + EXPIRED_LOG_EVERY_SECS
    ));
    // A clock that went back does not silence it for good.
    assert!(expired_log_due_in(&mut last, 7, 10));
}

/// w18-5 / w21-2: a bad derived bearer on `/hook` is a 401 each time, as a
/// plain one is (its log line goes through the same throttle).
#[tokio::test]
async fn a_repeated_bad_derived_bearer_is_still_401() {
    let addr = serve_test_app().await;
    for _ in 0..3 {
        let status = raw_status(
            addr,
            "POST /hook HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer fhk1_x\r\n\
             Content-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n",
            b"{}",
        )
        .await;
        assert!(status.contains("401"), "{status}");
    }
}

/// w77-1: the bundled Caddy lets an `/mcp` body as large as the hub's own
/// cap through, so a task attachment at its ceiling is not refused at the
/// proxy with a bare 413; every other path keeps its tight cap.
#[test]
fn the_bundled_caddy_lets_an_mcp_body_at_the_hub_cap_through() {
    let caddy = crate::repo_files::read("deploy/hub/Caddyfile");
    let block = |matcher: &str| -> u64 {
        let head = format!("request_body {matcher} {{");
        let at = caddy
            .find(&head)
            .unwrap_or_else(|| panic!("no `{head}` in the Caddyfile"));
        let line = caddy[at..]
            .lines()
            .find_map(|l| l.trim().strip_prefix("max_size "))
            .expect("a max_size line");
        let line = line.trim();
        let (n, mult) = if let Some(n) = line.strip_suffix("MiB") {
            (n, 1024 * 1024)
        } else if let Some(n) = line.strip_suffix("MB") {
            (n, 1_000_000)
        } else {
            panic!("unreadable max_size {line}")
        };
        n.trim().parse::<u64>().unwrap() * mult
    };
    assert!(caddy.contains("@mcp path /mcp /mcp/*"), "{caddy}");
    assert!(
        block("@mcp") >= MCP_BODY_MAX as u64,
        "/mcp cap under MCP_BODY_MAX"
    );
    assert!(
        block("@not_mcp") <= 2_000_000,
        "the other paths keep a tight cap"
    );
}
