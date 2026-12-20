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

/// The ring provider, the same one the OTLP push client uses. It has no
/// post-quantum key exchange, which rustls flags as deprecated; switching to
/// aws-lc-rs would add a C/CMake build dependency.
#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn build(f: &TlsFiles) -> anyhow::Result<ServerConfig> {
    let provider = Arc::new(provider());
    let chain = read_certs(&f.cert)?;
    let key_pem = fs::read(&f.key).with_context(|| format!("reading {}", f.key.display()))?;
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .with_context(|| format!("parsing {}", f.key.display()))?;
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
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
