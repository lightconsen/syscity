//! Native TLS listener for remote gateway access.
//!
//! The gateway is loopback-only by default. When it binds a reachable
//! interface, `validate_auth_config` requires a certificate/key pair so the
//! HTTP/WS control plane is served as HTTPS/WSS. A deployment behind a
//! TLS-terminating reverse proxy instead keeps the listener on loopback and
//! sets `security.tls.behind_tls_proxy` (enforced by middleware).
//!
//! Only HTTP/1.1 is offered over TLS: the WebSocket upgrade, streaming
//! responses and every REST surface work there, and keeping ALPN to
//! `http/1.1` avoids a second protocol path to audit. The same `Router` and
//! connection-info extension are used as `axum::serve`, so handlers and auth
//! see identical requests.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use axum::{Extension, Router};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;
use tracing::{debug, info, warn};

use crate::gateway::config::TlsConfig;

fn tls_config_error(message: impl Into<String>) -> crate::error::SyscityError {
    crate::error::SyscityError::Config(crate::error::ConfigError::InvalidValue {
        key: "security.tls".to_string(),
        message: message.into(),
    })
}

/// Load the PEM certificate chain and private key into a rustls acceptor.
///
/// Fails at startup with the offending path named — an operator should learn
/// about a bad key before the listener exists, not from a handshake failure.
pub fn load_tls_acceptor(tls: &TlsConfig) -> crate::Result<TlsAcceptor> {
    tls.validate()
        .map_err(|message| tls_config_error(format!("security.tls: {message}")))?;
    let cert_path = tls
        .cert_path
        .as_ref()
        .ok_or_else(|| tls_config_error("security.tls.cert_path is required for native TLS"))?;
    let key_path = tls
        .key_path
        .as_ref()
        .ok_or_else(|| tls_config_error("security.tls.key_path is required for native TLS"))?;

    let cert_bytes = std::fs::read(cert_path).map_err(|e| {
        tls_config_error(format!("cannot read certificate {}: {e}", cert_path.display()))
    })?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            tls_config_error(format!("certificate {} is not valid PEM: {e}", cert_path.display()))
        })?;
    if certs.is_empty() {
        return Err(tls_config_error(format!(
            "certificate {} contains no CERTIFICATE block",
            cert_path.display()
        )));
    }

    let key_bytes = std::fs::read(key_path).map_err(|e| {
        tls_config_error(format!("cannot read private key {}: {e}", key_path.display()))
    })?;
    let key = PrivateKeyDer::from_pem_slice(&key_bytes).map_err(|e| {
        tls_config_error(format!(
            "private key {} is not a supported PEM key: {e}",
            key_path.display()
        ))
    })?;

    // Select the provider explicitly: the dependency graph enables more than
    // one rustls provider feature, so the process-level default is ambiguous.
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| tls_config_error(format!("TLS protocol versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| {
            tls_config_error(format!("certificate and key do not form a usable TLS identity: {e}"))
        })?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Serve the gateway router over TLS until `shutdown_token` is cancelled.
///
/// Mirrors `axum::serve(...).with_graceful_shutdown(...)`: each accepted TCP
/// connection completes a TLS handshake (bounded by a timeout so a stalled
/// client cannot hold a task forever), then runs an HTTP/1.1 connection with
/// upgrades enabled for `/ws`. Connection tasks live in a [`JoinSet`] and are
/// drained — then aborted after a grace period — on shutdown.
pub async fn serve_tls(
    listener: TcpListener,
    app: Router,
    acceptor: TlsAcceptor,
    shutdown_token: CancellationToken,
) -> crate::Result<()> {
    let mut connections: JoinSet<()> = JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown_token.cancelled() => break,
            accepted = listener.accept() => {
                let (tcp, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        warn!(error = %e, "TLS listener accept failed");
                        continue;
                    }
                };
                if let Err(e) = tcp.set_nodelay(true) {
                    debug!(peer = %peer, error = %e, "could not set TCP_NODELAY on TLS connection");
                }
                let acceptor = acceptor.clone();
                let app = app.clone();
                let connection_shutdown = shutdown_token.clone();
                connections.spawn(async move {
                    serve_tls_connection(tcp, peer, app, acceptor, connection_shutdown).await;
                });
            }
            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(e) = joined {
                    debug!(error = %e, "TLS connection task ended unexpectedly");
                }
            }
        }
    }

    info!("TLS listener stopped accepting; draining active connections");
    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .is_err()
    {
        warn!("TLS connections did not drain within 5s; aborting remaining connections");
        connections.abort_all();
    }
    Ok(())
}

async fn serve_tls_connection(
    tcp: tokio::net::TcpStream,
    peer: SocketAddr,
    app: Router,
    acceptor: TlsAcceptor,
    connection_shutdown: CancellationToken,
) {
    let tls = match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            // Plaintext HTTP to the HTTPS port lands here: fail closed, no
            // response body that could leak or invite a downgrade.
            debug!(peer = %peer, error = %e, "TLS handshake failed");
            return;
        }
        Err(_) => {
            debug!(peer = %peer, "TLS handshake timed out");
            return;
        }
    };

    // Same ConnectInfo extension `axum::serve(...into_make_service_with_connect_info)`
    // installs, so IP-based checks and audit keep working over TLS.
    let router = app.layer(Extension(ConnectInfo(peer)));
    let service =
        TowerToHyperService::new(router.map_request(|req: Request<Incoming>| req.map(Body::new)));
    let conn = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        result = conn.as_mut() => {
            if let Err(e) = result {
                debug!(peer = %peer, error = %e, "TLS connection ended with error");
            }
        }
        _ = connection_shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            if let Err(e) = conn.as_mut().await {
                debug!(peer = %peer, error = %e, "TLS connection failed during graceful shutdown");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use axum::routing::get;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "syscity-tls-test-{}-{}-{label}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn nacl_like_invalid_pem_is_rejected_before_listening() {
        let dir = temp_dir("invalid");
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, "not a pem").expect("write cert");
        std::fs::write(&key, "not a pem").expect("write key");
        let tls = TlsConfig {
            cert_path: Some(cert),
            key_path: Some(key),
            behind_tls_proxy: false,
        };
        let err = match load_tls_acceptor(&tls) {
            Ok(_) => panic!("invalid PEM must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("cert.pem"), "{err}");
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("cleanup failed: {e}");
        }
    }

    #[test]
    fn half_configured_tls_is_rejected() {
        let tls = TlsConfig {
            cert_path: Some(PathBuf::from("/tmp/cert.pem")),
            key_path: None,
            behind_tls_proxy: false,
        };
        assert!(load_tls_acceptor(&tls).is_err());
        let both = TlsConfig {
            cert_path: Some(PathBuf::from("/tmp/cert.pem")),
            key_path: Some(PathBuf::from("/tmp/key.pem")),
            behind_tls_proxy: true,
        };
        let err = both
            .validate()
            .expect_err("native + proxy must be exclusive");
        assert!(err.contains("either"), "{err}");
    }

    /// Real handshake through the native listener. Certificates are generated
    /// at test time with `openssl` (no private key is checked in); the test
    /// probes the command and skips loudly where it is unavailable.
    #[tokio::test]
    async fn native_tls_listener_serves_https_and_refuses_plaintext() {
        let dir = temp_dir("handshake");
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        let generated = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                key.to_str().expect("utf8 key path"),
                "-out",
                cert.to_str().expect("utf8 cert path"),
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-addext",
                "keyUsage=critical,digitalSignature,keyEncipherment",
                "-addext",
                "extendedKeyUsage=serverAuth",
                "-addext",
                "subjectAltName=DNS:localhost,IP:127.0.0.1",
            ])
            .status();
        let ok = matches!(generated, Ok(status) if status.success());
        if !ok {
            eprintln!(
                "SKIP native_tls_listener_serves_https_and_refuses_plaintext: openssl unavailable"
            );
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                eprintln!("cleanup failed: {e}");
            }
            return;
        }

        let tls = TlsConfig {
            cert_path: Some(cert.clone()),
            key_path: Some(key.clone()),
            behind_tls_proxy: false,
        };
        let acceptor = load_tls_acceptor(&tls).expect("load generated cert");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = CancellationToken::new();
        let app = Router::new().route("/live", get(|| async { "alive" }));
        let server_shutdown = shutdown.clone();
        let server =
            tokio::spawn(async move { serve_tls(listener, app, acceptor, server_shutdown).await });

        // Plaintext HTTP to the TLS port must not get an HTTP response.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut plain = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let request = format!("GET /live HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        plain
            .write_all(request.as_bytes())
            .await
            .expect("write plaintext");
        let mut plain_buf = [0u8; 64];
        let plain_n = plain.read(&mut plain_buf).await.unwrap_or(0);
        let plain_reply = String::from_utf8_lossy(&plain_buf[..plain_n]);
        assert!(!plain_reply.contains("200"), "plaintext must not be answered: {plain_reply:?}");

        // A rustls client trusting the generated cert reaches /live.
        let certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(&std::fs::read(&cert).expect("read cert"))
                .collect::<Result<Vec<_>, _>>()
                .expect("parse cert");
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        for cert in certs {
            roots.add(cert).expect("add root");
        }
        let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
        let client_config = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect tls");
        let server_name = tokio_rustls::rustls::pki_types::ServerName::try_from("localhost")
            .expect("server name");
        let mut tls_stream = connector
            .connect(server_name, tcp)
            .await
            .expect("TLS handshake with generated cert");
        tls_stream
            .write_all(request.as_bytes())
            .await
            .expect("write https request");
        let mut response = Vec::new();
        tls_stream
            .read_to_end(&mut response)
            .await
            .expect("read response");
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 200"), "got {response:?}");
        assert!(response.contains("alive"), "got {response:?}");

        shutdown.cancel();
        let server_result = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server shuts down")
            .expect("server task joins");
        assert!(server_result.is_ok(), "server returned {server_result:?}");
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("cleanup failed: {e}");
        }
    }
}
