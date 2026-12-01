use anyhow::{anyhow, bail, Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Serves one (wildcard) certificate for every SNI name and can swap it at
/// runtime, so renewals (e.g. certbot every 60 days) need no restart.
#[derive(Debug)]
pub struct CertStore {
    cert_path: PathBuf,
    key_path: PathBuf,
    current: RwLock<Loaded>,
}

#[derive(Debug)]
struct Loaded {
    key: Arc<CertifiedKey>,
    pem: (Vec<u8>, Vec<u8>),
}

impl CertStore {
    pub fn load(cert_path: &Path, key_path: &Path) -> Result<Self> {
        let loaded = load(cert_path, key_path)?;
        Ok(Self {
            cert_path: cert_path.to_owned(),
            key_path: key_path.to_owned(),
            current: RwLock::new(loaded),
        })
    }

    /// Re-read the files. Returns whether the certificate changed.
    pub fn reload(&self) -> Result<bool> {
        let loaded = load(&self.cert_path, &self.key_path)?;
        let mut current = self.current.write().unwrap();
        if current.pem == loaded.pem {
            return Ok(false);
        }
        *current = loaded;
        Ok(true)
    }
}

impl ResolvesServerCert for CertStore {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.read().unwrap().key.clone())
    }
}

fn load(cert_path: &Path, key_path: &Path) -> Result<Loaded> {
    let cert_pem =
        std::fs::read(cert_path).with_context(|| format!("reading {}", cert_path.display()))?;
    let key_pem =
        std::fs::read(key_path).with_context(|| format!("reading {}", key_path.display()))?;

    let certs = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow!("parsing {}: {e:?}", cert_path.display()))?;
    if certs.is_empty() {
        bail!("no certificates found in {}", cert_path.display());
    }
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .map_err(|e| anyhow!("parsing {}: {e:?}", key_path.display()))?;
    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| anyhow!("unsupported private key {}: {e}", key_path.display()))?;

    let key = CertifiedKey::new(certs, signing_key);
    key.keys_match()
        .map_err(|e| anyhow!("certificate and key don't match: {e}"))?;
    Ok(Loaded {
        key: Arc::new(key),
        pem: (cert_pem, key_pem),
    })
}
