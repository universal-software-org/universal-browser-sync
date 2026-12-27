//! The HTTP server loop: the app's router on hyper, with the connection
//! timeouts `axum::serve` doesn't offer.

use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::Context;

use axum::Router;
use axum::extract::{ConnectInfo, Request};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::GracefulShutdown;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

/// How long shutdown waits for open requests and push channels to finish.
/// Push channels never finish on their own; clients reconnect elsewhere.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Waits up to `timeout` for enough initial bytes to identify HTTP/1 vs HTTP/2
/// without consuming them, closing silent or stalled connections before hyper's
/// auto-detector can block indefinitely.
async fn wait_for_preface(stream: &TcpStream, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 24];
    let mut prev = 0;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match tokio::time::timeout(remaining, stream.peek(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(n)) => {
                // Not an HTTP/2 preface: HTTP/1's own header_read_timeout takes over.
                if !H2_PREFACE.starts_with(&buf[..n]) || n >= H2_PREFACE.len() {
                    return true;
                }
                // Partial HTTP/2 preface: wait briefly before peeking again so we don't busy-spin.
                if n == prev {
                    tokio::time::sleep(Duration::from_millis(10).min(remaining)).await;
                }
                prev = n;
            }
        }
    }
}

/// Serves `router` on `listener` until `shutdown` resolves. A client gets
/// `header_timeout` to send each request's headers, including the idle wait
/// for the next request on a kept-alive connection (see
/// `Limits::request_header_timeout`), so a slow client can't hold a
/// connection, and a file descriptor, indefinitely. Handlers see the peer
/// address as `ConnectInfo<SocketAddr>`.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    header_timeout: Duration,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()> {
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout);
    // As `axum::serve` does: WebSockets over HTTP/2 need the CONNECT protocol.
    builder
        .http2()
        .timer(TokioTimer::new())
        .enable_connect_protocol()
        .max_concurrent_streams(32)
        .keep_alive_interval((header_timeout / 2).max(Duration::from_secs(1)))
        .keep_alive_timeout(Duration::from_secs(20).min(header_timeout));
    let graceful = GracefulShutdown::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let (stream, peer): (_, SocketAddr) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(conn) => conn,
                Err(e) => {
                    // Typically out of file descriptors: back off instead of spinning.
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let builder = builder.clone();
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            if !wait_for_preface(&stream, header_timeout).await {
                return;
            }
            let service = hyper::service::service_fn(move |mut req: Request<Incoming>| {
                req.extensions_mut().insert(ConnectInfo(peer));
                router.clone().oneshot(req)
            });
            let conn = builder
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .into_owned();
            let _ = watcher.watch(conn).await;
        });
    }
    drop(listener);
    if tokio::time::timeout(DRAIN_TIMEOUT, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::info!("closed connections still open after shutdown");
    }
    Ok(())
}

/// Asks the server listening on `bind` for `/healthz` and fails unless it
/// answers 200: the container health check, as the image has no curl. A
/// wildcard address (`0.0.0.0`) is checked on loopback.
pub async fn check_health(mut bind: SocketAddr) -> anyhow::Result<()> {
    if bind.ip().is_unspecified() {
        bind.set_ip(match bind {
            SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    let request = async {
        let mut stream = TcpStream::connect(bind).await?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        anyhow::Ok(response)
    };
    let response = tokio::time::timeout(HEALTH_CHECK_TIMEOUT, request)
        .await
        .context("no answer in time")?
        .with_context(|| format!("asking {bind}"))?;
    let response = String::from_utf8_lossy(&response);
    let status = response.lines().next().unwrap_or_default();
    let body = response.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    anyhow::ensure!(
        status.split_whitespace().nth(1) == Some("200"),
        "unhealthy: {status}: {body}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn silent_connections_time_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = serve(
                listener,
                Router::new(),
                Duration::from_millis(150),
                async move {
                    let _ = rx.await;
                },
            )
            .await;
        });

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 16];
        let closed = tokio::time::timeout(Duration::from_millis(600), stream.read(&mut buf)).await;
        let _ = tx.send(());
        let _ = server.await;
        assert!(
            matches!(closed, Ok(Ok(0))),
            "silent connection was not closed in time: {closed:?}"
        );
    }
}
