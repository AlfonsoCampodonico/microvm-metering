//! The Kubernetes client over HTTPS, as in a pod: the API server by IP, its
//! certificate signed by the cluster's CA, and a service account token.

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    thread,
};

use mvmeter_agent::kube::{Client, KubeConfig};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rustls::{
    crypto::aws_lc_rs,
    pki_types::{pem::PemObject, PrivateKeyDer},
    ServerConfig, ServerConnection, StreamOwned,
};

fn ca() -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::new(vec![]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

#[test]
fn lists_pods_from_an_https_api_server() {
    let cluster_ca = ca();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &cluster_ca)
        .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::from_pem_slice(key.serialize_pem().as_bytes()).unwrap(),
        )
        .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for tcp in listener.incoming() {
            // A client that rejects the certificate ends its connection.
            let _ = answer(tcp.unwrap(), config.clone());
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "secret\n").unwrap();
    let list = |ca_pem: String| {
        let ca_file = dir.path().join("ca.crt");
        std::fs::write(&ca_file, ca_pem).unwrap();
        let client = Client::new(KubeConfig {
            base_url: format!("https://127.0.0.1:{port}"),
            token_file: Some(token_file.clone()),
            ca_file: Some(ca_file),
        })
        .unwrap();
        client.list_pods("node-1")
    };
    let (pods, version) = list(cluster_ca.pem()).unwrap();
    assert_eq!(
        (pods[0].metadata.name.as_str(), version.as_str()),
        ("p", "7")
    );
    assert!(list(ca().pem()).is_err(), "trusted another CA");
}

fn answer(tcp: TcpStream, config: Arc<ServerConfig>) -> std::io::Result<()> {
    let conn = ServerConnection::new(config).map_err(std::io::Error::other)?;
    let mut tls = BufReader::new(StreamOwned::new(conn, tcp));
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if tls.read_line(&mut head)? == 0 {
            return Ok(());
        }
    }
    let ok = head.to_lowercase().contains("authorization: bearer secret");
    let status = if ok { "200 OK" } else { "401 Unauthorized" };
    let body = r#"{"metadata":{"resourceVersion":"7"},"items":[{"metadata":{"name":"p"}}]}"#;
    write!(
        tls.get_mut(),
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
