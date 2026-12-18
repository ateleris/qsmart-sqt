// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Serving the Runner API over HTTPS (SRS-IF-010).
//!
//! With a `tls:` section in its configuration the Runner serves HTTPS only,
//! with the configured certificate chain and key, using rustls and the ring
//! crypto provider (no OpenSSL). The certificate and key are loaded and
//! checked at start-up, so a bad file stops the Runner before it binds.

use std::{
    future::Future as _,
    io::ErrorKind,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::Router;
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto,
    service::TowerToHyperService,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpListener,
    sync::Semaphore,
};
use tokio_rustls::TlsAcceptor;

use crate::config::TlsConfig;

/// Load the certificate chain and private key of `tls` into a rustls server
/// configuration.
///
/// # Errors
///
/// Returns an error naming the file if either cannot be read or holds no
/// certificate or key, and an error if the key does not belong to the leaf
/// certificate.
pub fn load_server_config(tls: &TlsConfig) -> Result<Arc<rustls::ServerConfig>> {
    let certs = read_certs(&tls.cert)?;
    let key = PrivateKeyDer::from_pem_file(&tls.key).with_context(|| {
        format!("tls.key: no PEM private key could be read from {}", tls.key.display())
    })?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("tls: the ring provider supports no default protocol version")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("tls: the private key does not match the certificate, or is unsupported")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_file_iter(path)
        .with_context(|| format!("tls.cert: cannot read {}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("tls.cert: {} is not valid PEM", path.display()))?;
    anyhow::ensure!(!certs.is_empty(), "tls.cert: {} holds no certificate", path.display());
    Ok(certs)
}

/// Limits that keep slow or idle clients from tying up the Runner (#145, #146).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Most connections served at once; further clients wait in the listen
    /// backlog until one closes.
    pub max_connections: usize,
    /// Time a client has to complete the TLS handshake.
    pub handshake_timeout: Duration,
    /// Time a client has to send the headers of an HTTP/1 request.
    pub header_read_timeout: Duration,
    /// Time a connection may sit without reading or writing a single byte
    /// (HTTP/1 keep-alive and HTTP/2 alike) before it is closed, freeing its
    /// connection slot (#146).
    pub idle_timeout: Duration,
    /// How often an idle HTTP/2 connection is pinged to check that the client
    /// is still there (#146).
    pub h2_keep_alive_interval: Duration,
    /// How long an HTTP/2 keep-alive ping may stay unanswered before the
    /// connection is closed (#146).
    pub h2_keep_alive_timeout: Duration,
}

impl Default for Limits {
    /// 256 connections, 10 s for the handshake, 30 s for request headers,
    /// 60 s of idleness, HTTP/2 pinged every 30 s with a 10 s answer window.
    fn default() -> Self {
        Self {
            max_connections: 256,
            handshake_timeout: Duration::from_secs(10),
            header_read_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_mins(1),
            h2_keep_alive_interval: Duration::from_secs(30),
            h2_keep_alive_timeout: Duration::from_secs(10),
        }
    }
}

/// Serve `app` over HTTPS on `listener` with the default [`Limits`], for as
/// long as the process runs.
pub async fn serve(listener: TcpListener, app: Router, tls: Arc<rustls::ServerConfig>) {
    serve_with(listener, app, tls, Limits::default()).await;
}

/// Serve `app` over plain HTTP on `listener` with the default [`Limits`], for
/// as long as the process runs. The same connection limits as the HTTPS path
/// apply: a client that sends no request, or sends slow headers, loses its
/// connection (#146).
pub async fn serve_plain(listener: TcpListener, app: Router) {
    serve_loop(listener, app, None, Limits::default()).await;
}

/// Serve `app` over HTTPS on `listener` within `limits`.
///
/// Each connection is handled on its own task; a client that fails the TLS
/// handshake (for example one speaking plain HTTP), takes longer than the
/// handshake timeout for it, or sends no request headers within the header
/// timeout only loses its connection. A failed `accept` (for example when the
/// process is out of file descriptors) is logged and the loop goes on, as
/// `axum::serve` does on the plain-HTTP path, so one bad moment does not stop
/// the Runner and its queued jobs.
pub async fn serve_with(
    listener: TcpListener,
    app: Router,
    tls: Arc<rustls::ServerConfig>,
    limits: Limits,
) {
    serve_loop(listener, app, Some(TlsAcceptor::from(tls)), limits).await;
}

async fn serve_loop(
    listener: TcpListener,
    app: Router,
    acceptor: Option<TlsAcceptor>,
    limits: Limits,
) {
    let slots = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return; // the semaphore is never closed
        };
        let (stream, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                tracing::warn!(error = %e, "accepting a connection failed");
                tokio::time::sleep(accept_backoff(&e)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            if let Some(acceptor) = acceptor {
                handle_tls(acceptor, stream, peer, app, limits).await;
            } else {
                serve_connection(stream, peer, app, limits).await;
            }
            drop(slot);
        });
    }
}

/// How long to wait after a failed `accept`: a second when the process or
/// system is out of file descriptors, so connections can close first;
/// otherwise (an aborted or reset connection) not noticeably.
fn accept_backoff(e: &std::io::Error) -> Duration {
    // EMFILE (24) and ENFILE (23) on Linux.
    if matches!(e.raw_os_error(), Some(23 | 24)) {
        Duration::from_secs(1)
    } else {
        Duration::from_millis(10)
    }
}

async fn handle_tls(
    acceptor: TlsAcceptor,
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    app: Router,
    limits: Limits,
) {
    let handshake = tokio::time::timeout(limits.handshake_timeout, acceptor.accept(stream));
    let stream = match handshake.await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::debug!(%peer, error = %e, "TLS handshake failed");
            return;
        }
        Err(_) => {
            tracing::debug!(%peer, "TLS handshake timed out");
            return;
        }
    };
    serve_connection(stream, peer, app, limits).await;
}

/// Serve one connection with the protocol limits: HTTP/1 header read timeout,
/// HTTP/2 keep-alive pings, and the idle timeout that closes a connection
/// that stops talking altogether (#146).
async fn serve_connection<S>(stream: S, peer: SocketAddr, app: Router, limits: Limits)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = TowerToHyperService::new(app);
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new()).header_read_timeout(limits.header_read_timeout);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(limits.h2_keep_alive_interval)
        .keep_alive_timeout(limits.h2_keep_alive_timeout);
    let io = TokioIo::new(IdleTimeout::new(stream, limits.idle_timeout));
    if let Err(e) = builder.serve_connection(io, service).await {
        tracing::debug!(%peer, error = %e, "connection ended with an error");
    }
}

/// A connection stream that fails with `TimedOut` once it has been idle —
/// read or written no byte — for `idle`. Hyper polls the connection for the
/// next request while a keep-alive connection waits, so the timeout fires
/// there and the connection closes, freeing its slot (#146).
struct IdleTimeout<S> {
    inner: S,
    idle: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
}

impl<S> IdleTimeout<S> {
    fn new(inner: S, idle: Duration) -> Self {
        let deadline = tokio::time::Instant::now() + idle;
        Self { inner, idle, sleep: Box::pin(tokio::time::sleep_until(deadline)) }
    }

    fn touch(&mut self) {
        let deadline = tokio::time::Instant::now() + self.idle;
        self.sleep.as_mut().reset(deadline);
    }

    /// `Ready` with the error once the idle deadline has passed, `Pending`
    /// with the timer's waker registered otherwise.
    fn poll_expired(&mut self, cx: &mut TaskContext<'_>) -> Poll<std::io::Error> {
        if self.sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(std::io::Error::new(
                ErrorKind::TimedOut,
                "connection idle timeout",
            ));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for IdleTimeout<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let me = self.as_mut().get_mut();
        let before = buf.filled().len();
        let polled = Pin::new(&mut me.inner).poll_read(cx, buf);
        match polled {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    me.touch();
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match me.poll_expired(cx) {
                Poll::Ready(err) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for IdleTimeout<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let me = self.as_mut().get_mut();
        let polled = Pin::new(&mut me.inner).poll_write(cx, buf);
        match polled {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    me.touch();
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match me.poll_expired(cx) {
                Poll::Ready(err) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        let me = self.as_mut().get_mut();
        let polled = Pin::new(&mut me.inner).poll_flush(cx);
        match polled {
            Poll::Pending => match me.poll_expired(cx) {
                Poll::Ready(err) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            },
            other @ Poll::Ready(_) => other,
        }
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        let me = self.as_mut().get_mut();
        let polled = Pin::new(&mut me.inner).poll_shutdown(cx);
        match polled {
            Poll::Pending => match me.poll_expired(cx) {
                Poll::Ready(err) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            },
            other @ Poll::Ready(_) => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::get;

    use super::*;

    /// A self-signed certificate for `localhost`, written to `dir` as PEM.
    fn self_signed(dir: &Path) -> (TlsConfig, String) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = cert.cert.pem();
        let tls = TlsConfig { cert: dir.join("cert.pem"), key: dir.join("key.pem") };
        std::fs::write(&tls.cert, &cert_pem).unwrap();
        std::fs::write(&tls.key, cert.signing_key.serialize_pem()).unwrap();
        (tls, cert_pem)
    }

    /// Serve a health route over TLS on an ephemeral port; returns the port.
    async fn serve_health(tls: &TlsConfig) -> u16 {
        let config = load_server_config(tls).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().route("/api/v1/health", get(|| async { "ok" }));
        tokio::spawn(serve(listener, app, config));
        port
    }

    /// Verifies: SRS-INST-001
    #[test]
    fn running_out_of_file_descriptors_backs_off_longer() {
        let emfile = std::io::Error::from_raw_os_error(24);
        let aborted = std::io::Error::from(std::io::ErrorKind::ConnectionAborted);
        assert_eq!(accept_backoff(&emfile), Duration::from_secs(1));
        assert!(accept_backoff(&aborted) < Duration::from_millis(100));
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn a_client_that_never_completes_the_handshake_is_dropped() {
        use tokio::io::AsyncReadExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (tls, _) = self_signed(dir.path());
        let config = load_server_config(&tls).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let limits = Limits { handshake_timeout: Duration::from_millis(200), ..Limits::default() };
        tokio::spawn(serve_with(listener, Router::new(), config, limits));

        let mut idle = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut buf = [0u8; 16];
        let read = tokio::time::timeout(Duration::from_secs(3), idle.read(&mut buf))
            .await
            .expect("the server closes an idle connection after the handshake timeout");
        assert_eq!(read.unwrap_or(0), 0, "the connection is closed, not answered");
    }

    /// Verifies: SRS-INST-001
    #[tokio::test]
    async fn connections_beyond_the_limit_wait_for_a_free_slot() {
        let dir = tempfile::tempdir().unwrap();
        let (tls, cert_pem) = self_signed(dir.path());
        let config = load_server_config(&tls).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let limits = Limits {
            max_connections: 1,
            handshake_timeout: Duration::from_millis(500),
            ..Limits::default()
        };
        let app = Router::new().route("/api/v1/health", get(|| async { "ok" }));
        tokio::spawn(serve_with(listener, app, config, limits));

        // An idle client takes the only slot until its handshake times out;
        // a real client is served once the slot is free.
        let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let client = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap())
            .resolve("localhost", ([127, 0, 0, 1], port).into())
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let resp = client.get(format!("https://localhost:{port}/api/v1/health")).send().await;
        assert!(resp.unwrap().status().is_success());
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "the second connection had to wait for the first slot"
        );
    }

    /// Verifies: SRS-IF-010, SRS-INST-001
    #[tokio::test]
    async fn an_idle_connection_does_not_block_other_clients() {
        let dir = tempfile::tempdir().unwrap();
        let (tls, cert_pem) = self_signed(dir.path());
        let port = serve_health(&tls).await;

        // A client that connects and never starts the handshake.
        let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();

        let client = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap())
            .resolve("localhost", ([127, 0, 0, 1], port).into())
            .build()
            .unwrap();
        let resp = tokio::time::timeout(
            Duration::from_secs(5),
            client.get(format!("https://localhost:{port}/api/v1/health")).send(),
        )
        .await
        .expect("served while another connection idles")
        .unwrap();
        assert!(resp.status().is_success());
    }

    /// Verifies: SRS-IF-010, SRS-INST-001
    #[tokio::test]
    async fn serves_https_to_a_client_that_trusts_the_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let (tls, cert_pem) = self_signed(dir.path());
        let port = serve_health(&tls).await;

        let client = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap())
            .resolve("localhost", ([127, 0, 0, 1], port).into())
            .build()
            .unwrap();
        let resp =
            client.get(format!("https://localhost:{port}/api/v1/health")).send().await.unwrap();
        assert!(resp.status().is_success());
        assert_eq!(resp.text().await.unwrap(), "ok");
    }

    /// Verifies: SRS-IF-010
    #[tokio::test]
    async fn refuses_plain_http_and_untrusted_clients() {
        let dir = tempfile::tempdir().unwrap();
        let (tls, _) = self_signed(dir.path());
        let port = serve_health(&tls).await;

        // Plain HTTP on the TLS port gets no HTTP answer.
        let plain = reqwest::get(format!("http://127.0.0.1:{port}/api/v1/health")).await;
        assert!(plain.is_err(), "plain HTTP must not be served: {plain:?}");

        // A client that does not trust the certificate fails verification.
        let untrusted = reqwest::Client::builder()
            .resolve("localhost", ([127, 0, 0, 1], port).into())
            .build()
            .unwrap()
            .get(format!("https://localhost:{port}/api/v1/health"))
            .send()
            .await;
        assert!(untrusted.is_err(), "an unverified certificate must be refused");
    }

    /// Verifies: SRS-IF-010
    #[test]
    fn missing_or_malformed_files_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (good, _) = self_signed(dir.path());

        let missing = TlsConfig { cert: dir.path().join("nope.pem"), key: good.key.clone() };
        let err = format!("{:#}", load_server_config(&missing).unwrap_err());
        assert!(err.contains("tls.cert") && err.contains("nope.pem"), "{err}");

        let garbage = dir.path().join("garbage.pem");
        std::fs::write(&garbage, "not a certificate").unwrap();
        let no_cert = TlsConfig { cert: garbage.clone(), key: good.key.clone() };
        assert!(format!("{:#}", load_server_config(&no_cert).unwrap_err()).contains("tls.cert"));

        let no_key = TlsConfig { cert: good.cert.clone(), key: garbage };
        assert!(format!("{:#}", load_server_config(&no_key).unwrap_err()).contains("tls.key"));
    }

    /// Verifies: SRS-IF-010
    #[test]
    fn a_key_of_another_certificate_is_rejected() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (tls_a, _) = self_signed(a.path());
        let (tls_b, _) = self_signed(b.path());
        let mixed = TlsConfig { cert: tls_a.cert, key: tls_b.key };
        assert!(load_server_config(&mixed).is_err());
    }

    // --- Idle timeout and header timeout (#146) -----------------------------

    /// The idle timeout closes a quiet stream, and traffic resets it — the
    /// mechanism that keeps HTTP/1 keep-alive and HTTP/2 connections from
    /// holding their slot forever (#146).
    /// Verifies: SRS-RES-003, SRS-INST-001
    #[tokio::test]
    async fn the_idle_timeout_closes_a_quiet_stream_and_activity_resets_it() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (near, mut far) = tokio::io::duplex(64);
        let mut io = IdleTimeout::new(near, Duration::from_millis(150));
        // Activity every 60 ms keeps it alive well past the idle timeout.
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            far.write_all(b"x").await.unwrap();
            let mut byte = [0u8; 1];
            io.read_exact(&mut byte).await.unwrap();
            assert_eq!(byte, [b'x']);
        }
        // Silence: the next read fails with TimedOut instead of hanging.
        let mut byte = [0u8; 1];
        let err = io.read(&mut byte).await.expect_err("an idle stream times out");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
    }

    /// On the plain-HTTP path a client that sends nothing, and a keep-alive
    /// connection that stops sending requests, are both closed after the idle
    /// timeout (#146).
    /// Verifies: SRS-RES-003, SRS-INST-001
    #[tokio::test]
    async fn a_plain_http_connection_idle_is_closed_after_the_idle_timeout() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().route("/api/v1/health", get(|| async { "ok" }));
        let limits = Limits { idle_timeout: Duration::from_millis(200), ..Limits::default() };
        tokio::spawn(serve_loop(listener, app, None, limits));

        let mut idle = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut buf = [0u8; 32];
        let read = tokio::time::timeout(Duration::from_secs(3), idle.read(&mut buf))
            .await
            .expect("an idle connection must be closed");
        assert_eq!(read.unwrap_or(0), 0, "closed, not answered");

        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        conn.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let mut response = Vec::new();
        let mut chunk = [0u8; 256];
        while !response.ends_with(b"ok") {
            let n = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut chunk))
                .await
                .expect("the response arrives")
                .unwrap();
            assert!(n > 0, "the server answered and kept the connection alive");
            response.extend_from_slice(&chunk[..n]);
        }
        let after = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut chunk))
            .await
            .expect("a keep-alive connection is closed after the idle timeout");
        assert_eq!(after.unwrap_or(0), 0, "closed after the response");
    }
}
