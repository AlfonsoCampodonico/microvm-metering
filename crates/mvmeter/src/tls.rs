//! TLS for `mvmeter serve`, with certificates reloaded from disk when they
//! change (cert-manager and similar rotate them in place).

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{bail, Context};
use rustls::{
    crypto::{aws_lc_rs, CryptoProvider},
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
    RootCertStore, ServerConfig,
};

/// Server certificate, key and optional client CA paths.
#[derive(Debug, Clone)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
    /// When set, clients must present a certificate signed by this CA.
    pub client_ca: Option<PathBuf>,
    /// Accept only X25519MLKEM768 key exchange (TLS 1.3).
    pub pq_only: bool,
}

/// Holds the current server config and rebuilds it when any file's
/// modification time changes. A bad rotation keeps the previous config.
pub struct Reloader {
    files: TlsFiles,
    stamp: Vec<Option<SystemTime>>,
    config: Arc<ServerConfig>,
}

impl Reloader {
    pub fn new(files: TlsFiles) -> anyhow::Result<Self> {
        let config = Arc::new(build(&files)?);
        Ok(Reloader {
            stamp: stamps(&files),
            files,
            config,
        })
    }

    /// The config to use for the next connection.
    pub fn config(&mut self) -> Arc<ServerConfig> {
        let now = stamps(&self.files);
        if now != self.stamp {
            // Stamps advance only on success, so a half-written rotation
            // (new cert, old key) is retried on the next connection.
            match build(&self.files) {
                Ok(c) => {
                    eprintln!("mvmeter: reloaded TLS certificates");
                    self.stamp = now;
                    self.config = Arc::new(c);
                }
                Err(e) => eprintln!("mvmeter: keeping old TLS config, reload failed: {e:#}"),
            }
        }
        self.config.clone()
    }
}

fn stamps(f: &TlsFiles) -> Vec<Option<SystemTime>> {
    std::iter::once(&f.cert)
        .chain(std::iter::once(&f.key))
        .chain(f.client_ca.iter())
        .map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
        .collect()
}

fn read_certs(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let pem = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("parsing {}", path.display()))?;
    if certs.is_empty() {
        bail!("no certificates in {}", path.display());
    }
    Ok(certs)
}

/// The crypto provider for every TLS connection mvmeter makes or accepts:
/// aws-lc-rs, which offers the hybrid post-quantum key exchange
/// X25519MLKEM768 first and falls back to classical groups for peers that
/// lack it. With `pq_only`, X25519MLKEM768 is the only group offered, so
/// peers without it (and TLS 1.2) cannot connect.
pub fn provider(pq_only: bool) -> CryptoProvider {
    let mut p = aws_lc_rs::default_provider();
    if pq_only {
        p.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    }
    p
}

/// TLS versions to allow: 1.3 only when post-quantum is required, since
/// the hybrid group is TLS 1.3-only.
pub fn versions(pq_only: bool) -> &'static [&'static rustls::SupportedProtocolVersion] {
    static TLS13_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];
    if pq_only {
        TLS13_ONLY
    } else {
        rustls::DEFAULT_VERSIONS
    }
}

fn build(f: &TlsFiles) -> anyhow::Result<ServerConfig> {
    let provider = Arc::new(provider(f.pq_only));
    let chain = read_certs(&f.cert)?;
    let key_pem = fs::read(&f.key).with_context(|| format!("reading {}", f.key.display()))?;
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .with_context(|| format!("parsing {}", f.key.display()))?;
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions(f.pq_only))
        .context("TLS protocol versions")?;
    let builder = match &f.client_ca {
        None => builder.with_no_client_auth(),
        Some(ca) => {
            let mut roots = RootCertStore::empty();
            for c in read_certs(ca)? {
                roots
                    .add(c)
                    .with_context(|| format!("adding CA from {}", ca.display()))?;
            }
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .context("client certificate verifier")?;
            builder.with_client_cert_verifier(verifier)
        }
    };
    let mut config = builder
        .with_single_cert(chain, key)
        .context("server certificate and key do not match")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use rustls::{pki_types::ServerName, ClientConfig, ClientConnection, StreamOwned};
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        thread,
        time::Duration,
    };

    /// A CA and a `localhost` leaf, written to a temp dir.
    fn pki() -> (tempfile::TempDir, TlsFiles, CertificateDer<'static>) {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&leaf_key, &ca)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let files = TlsFiles {
            cert: dir.path().join("tls.crt"),
            key: dir.path().join("tls.key"),
            client_ca: None,
            pq_only: false,
        };
        fs::write(&files.cert, leaf.pem()).unwrap();
        fs::write(&files.key, leaf_key.serialize_pem()).unwrap();
        let ca_der = CertificateDer::from(ca.der().to_vec());
        (dir, files, ca_der)
    }

    fn start(files: TlsFiles) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        drop(l);
        let a = addr.clone();
        let r = Reloader::new(files).unwrap();
        thread::spawn(move || crate::http::serve(&a, Some(r), || Ok("m 1\n".into())));
        thread::sleep(Duration::from_millis(150));
        addr
    }

    /// GET /healthz; returns the negotiated key exchange group name.
    fn get(
        addr: &str,
        ca: &CertificateDer<'static>,
        provider: CryptoProvider,
    ) -> Result<String, String> {
        let mut roots = RootCertStore::empty();
        roots.add(ca.clone()).unwrap();
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let conn =
            ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
                .unwrap();
        let mut s = StreamOwned::new(conn, TcpStream::connect(addr).unwrap());
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .map_err(|e| e.to_string())?;
        let mut resp = String::new();
        // The server closes without close_notify; take what arrived.
        let _ = s.read_to_string(&mut resp);
        if !resp.starts_with("HTTP/1.1 200") {
            return Err(format!("bad response: {resp:?}"));
        }
        let group = s.conn.negotiated_key_exchange_group().unwrap();
        Ok(format!("{:?}", group.name()))
    }

    fn classical_only() -> CryptoProvider {
        let mut p = aws_lc_rs::default_provider();
        p.kx_groups = vec![aws_lc_rs::kx_group::X25519];
        p
    }

    #[test]
    fn prefers_post_quantum_and_falls_back() {
        let (_dir, files, ca) = pki();
        let addr = start(files);
        assert_eq!(get(&addr, &ca, provider(false)).unwrap(), "X25519MLKEM768");
        assert_eq!(get(&addr, &ca, classical_only()).unwrap(), "X25519");
    }

    #[test]
    fn require_post_quantum_rejects_classical_clients() {
        let (_dir, mut files, ca) = pki();
        files.pq_only = true;
        let addr = start(files);
        assert_eq!(get(&addr, &ca, provider(false)).unwrap(), "X25519MLKEM768");
        assert!(get(&addr, &ca, classical_only()).is_err());
    }
}
