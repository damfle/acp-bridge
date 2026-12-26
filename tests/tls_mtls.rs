//! Integration tests for TLS/mTLS on the bridge's ACP HTTP/SSE connection
//! (issue #1).
//!
//! A local rustls server is started with a throwaway PKI (generated with
//! rcgen): one CA, one server certificate (IP SAN 127.0.0.1), one client
//! certificate. The tests check that the bridge's HTTP client connects over
//! TLS with a private CA, over mTLS with a client identity, and that the
//! handshake fails when the CA or the client identity is missing.

use acp_bridge::client::create_http_client;
use acp_bridge::tls::TlsConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// A throwaway PKI: one CA plus one server and one client certificate.
struct TestPki {
    dir: PathBuf,
    ca_cert: rcgen::Certificate,
    server_cert: rcgen::Certificate,
    server_key_der: Vec<u8>,
    client_cert_pem: String,
    client_key_pem: String,
}

impl TestPki {
    fn generate(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("acp-tls-it-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

        // "127.0.0.1" parses as an IP SAN, matching the URL host
        let mut server_params =
            rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        server_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let server_key = rcgen::KeyPair::generate().unwrap();
        let server_cert = server_params.signed_by(&server_key, &issuer).unwrap();

        let mut client_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        client_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        let client_key = rcgen::KeyPair::generate().unwrap();
        let client_cert = client_params.signed_by(&client_key, &issuer).unwrap();

        let pki = Self {
            dir,
            ca_cert,
            server_cert,
            server_key_der: server_key.serialize_der(),
            client_cert_pem: client_cert.pem(),
            client_key_pem: client_key.serialize_pem(),
        };

        std::fs::write(pki.dir.join("ca.pem"), pki.ca_cert.pem()).unwrap();
        std::fs::write(pki.dir.join("client.pem"), &pki.client_cert_pem).unwrap();
        std::fs::write(pki.dir.join("client-key.pem"), &pki.client_key_pem).unwrap();
        pki
    }

    fn tls_config(&self, with_identity: bool) -> TlsConfig {
        TlsConfig {
            ca_cert: Some(self.dir.join("ca.pem")),
            client_cert: with_identity.then(|| self.dir.join("client.pem")),
            client_key: with_identity.then(|| self.dir.join("client-key.pem")),
        }
    }
}

impl Drop for TestPki {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// Start a one-shot-per-connection TLS HTTP server; returns its address.
///
/// When `require_client_cert` is set, the server demands a certificate signed
/// by the test CA (mTLS).
async fn spawn_tls_server(pki: &TestPki, require_client_cert: bool) -> SocketAddr {
    let mut roots = RootCertStore::empty();
    roots.add(pki.ca_cert.der().clone()).unwrap();

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap();
    let config = if require_client_cert {
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .unwrap();
        builder
            .with_client_cert_verifier(verifier)
            .with_single_cert(server_chain(pki), server_key(pki))
            .unwrap()
    } else {
        builder
            .with_no_client_auth()
            .with_single_cert(server_chain(pki), server_key(pki))
            .unwrap()
    };

    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let mut tls = match acceptor.accept(stream).await {
                    Ok(tls) => tls,
                    Err(_) => return, // handshake rejected (expected in negative tests)
                };
                // Read the HTTP request headers
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let body = "hello over tls";
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tls.write_all(response.as_bytes()).await;
            });
        }
    });

    addr
}

fn server_chain(pki: &TestPki) -> Vec<CertificateDer<'static>> {
    vec![pki.server_cert.der().clone()]
}

fn server_key(pki: &TestPki) -> PrivateKeyDer<'static> {
    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.server_key_der.clone()))
}

async fn get(client: &reqwest::Client, addr: SocketAddr) -> reqwest::Result<reqwest::Response> {
    client.get(format!("https://{addr}/acp")).send().await
}

#[tokio::test]
async fn mtls_handshake_succeeds_with_ca_and_client_identity() {
    let pki = TestPki::generate("mtls-ok");
    let addr = spawn_tls_server(&pki, true).await;

    let client = create_http_client(&pki.tls_config(true)).unwrap();
    let resp = get(&client, addr).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "hello over tls");
}

#[tokio::test]
async fn tls_with_private_ca_succeeds_without_client_cert() {
    let pki = TestPki::generate("tls-ok");
    let addr = spawn_tls_server(&pki, false).await;

    let client = create_http_client(&pki.tls_config(false)).unwrap();
    let resp = get(&client, addr).await.unwrap();
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn handshake_fails_without_private_ca() {
    let pki = TestPki::generate("no-ca");
    let addr = spawn_tls_server(&pki, false).await;

    // System roots only: the test CA is unknown, so verification must fail
    let client = create_http_client(&TlsConfig::default()).unwrap();
    let err = get(&client, addr).await.unwrap_err();
    assert!(err.is_connect(), "expected a connect error, got: {err}");
}

/// Collect the full error chain of a reqwest error into one string
fn error_chain(err: &reqwest::Error) -> String {
    let mut chain = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(e) = source {
        chain.push_str(": ");
        chain.push_str(&e.to_string());
        source = e.source();
    }
    chain
}

#[tokio::test]
async fn handshake_fails_without_client_identity_when_server_requires_mtls() {
    let pki = TestPki::generate("no-id");
    let addr = spawn_tls_server(&pki, true).await;

    // CA is trusted but no client certificate is presented: the server rejects
    // the handshake with a fatal alert (TLS 1.3: after the client flight).
    let client = create_http_client(&pki.tls_config(false)).unwrap();
    let err = get(&client, addr).await.unwrap_err();
    let chain = error_chain(&err);
    assert!(
        chain.contains("alert") || chain.contains("certificate"),
        "expected a TLS alert/certificate error, got: {chain}"
    );
}

#[tokio::test]
async fn plain_http_still_works_when_tls_unset() {
    // The TLS config must not affect plain http:// URLs
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await
            .unwrap();
    });

    let client = create_http_client(&TlsConfig::default()).unwrap();
    let resp = client
        .get(format!("http://{addr}/acp"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}
