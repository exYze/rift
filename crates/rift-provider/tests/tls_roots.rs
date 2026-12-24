//! Regression test for issue #53: an HTTPS endpoint whose certificate chain
//! ends at a CA outside the bundled Mozilla set must work when the system
//! trusts that CA. With `reqwest`'s `rustls-tls` feature alone the root store
//! was the bundled set and nothing else, so every self-hosted gateway behind
//! an organization CA failed with `UnknownIssuer`.
//!
//! `SSL_CERT_FILE` stands in for the system store here: when it is set, the
//! loader reads it instead of the platform store on every OS, which makes the
//! test hermetic and identical on Linux, macOS and Windows.
//!
//! The fixtures in `tests/fixtures/tls` are throwaway. `ca.pem` and
//! `other-ca.pem` are self-signed CAs whose private keys were deleted when
//! they were generated; `server.pem` / `server.key` is a leaf for 127.0.0.1
//! signed by `ca.pem`. Nothing trusts any of them outside this test.
//!
//! This is the only test in this binary on purpose: it sets process-wide
//! environment variables.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("tls")
        .join(name)
}

/// A one-route HTTPS server on a free local port, presenting the fixture
/// leaf certificate. Answers every request with `200 ok`.
async fn serve_https() -> std::net::SocketAddr {
    let certs = vec![CertificateDer::from_pem_file(fixture("server.pem")).expect("server cert")];
    let key = PrivateKeyDer::from_pem_file(fixture("server.key")).expect("server key");
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // A client that refuses the certificate drops the handshake
                // here. That is the negative half of the test working.
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn trusts_a_ca_from_the_system_store_and_still_rejects_unknown_ones() {
    let addr = serve_https().await;
    let url = format!("https://{addr}/");
    std::env::remove_var("SSL_CERT_DIR");

    // The store holds some other CA: the server must be refused. This is
    // what keeps the positive case below honest (the client is verifying,
    // not accepting everything).
    std::env::set_var("SSL_CERT_FILE", fixture("other-ca.pem"));
    let refused = rift_provider::http_client().get(&url).send().await;
    let err = refused.expect_err("a server signed by an untrusted CA must be refused");
    let detail = format!("{err:?}");
    assert!(
        detail.contains("UnknownIssuer") || detail.to_lowercase().contains("certificate"),
        "expected a certificate verification failure, got: {detail}"
    );

    // The store holds the server's CA: the request goes through.
    std::env::set_var("SSL_CERT_FILE", fixture("ca.pem"));
    let resp = rift_provider::http_client()
        .get(&url)
        .send()
        .await
        .expect("a CA from the system store must be trusted");
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.expect("body"), "ok");
}
