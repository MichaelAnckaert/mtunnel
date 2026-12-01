use rand::Rng;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};

use crate::Args;

/// A client's data connection, handed from the control listener to the
/// HTTPS task that is waiting for it.
pub type DataStream = tokio_rustls::server::TlsStream<TcpStream>;

pub struct Tunnel {
    pub session: u64,
    /// Ids of visitor connections the client should pick up.
    pub conn_tx: mpsc::Sender<u64>,
}

pub struct State {
    pub domain: String,
    domain_suffix: String,
    tokens: Vec<String>,
    reserved: Vec<String>,
    pub public_port: u16,
    pub tunnels: Mutex<HashMap<String, Tunnel>>,
    pub pending: Mutex<HashMap<u64, oneshot::Sender<DataStream>>>,
}

pub enum RegisterError {
    Invalid(String),
    Taken(String),
}

impl State {
    pub fn new(args: &Args) -> Self {
        let domain = args.domain.trim_matches('.').to_ascii_lowercase();
        Self {
            domain_suffix: format!(".{domain}"),
            domain,
            tokens: args
                .tokens
                .iter()
                .filter(|t| !t.is_empty())
                .cloned()
                .collect(),
            reserved: args
                .reserved
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect(),
            public_port: args.public_port.unwrap_or(args.https_addr.port()),
            tunnels: Mutex::default(),
            pending: Mutex::default(),
        }
    }

    pub fn check_token(&self, token: Option<&str>) -> bool {
        if self.tokens.is_empty() {
            return true;
        }
        let Some(token) = token else { return false };
        // Check every token in constant time so timing doesn't leak which one is close.
        self.tokens
            .iter()
            .fold(false, |ok, t| ok | ct_eq(t.as_bytes(), token.as_bytes()))
    }

    pub fn url_for(&self, subdomain: &str) -> String {
        match self.public_port {
            443 => format!("https://{subdomain}.{}", self.domain),
            port => format!("https://{subdomain}.{}:{port}", self.domain),
        }
    }

    /// Map a hostname like `myapp.example.com` to `myapp`.
    pub fn subdomain_of<'a>(&self, host: &'a str) -> Option<&'a str> {
        host.strip_suffix(&self.domain_suffix)
            .filter(|s| mtunnel_proto::is_valid_subdomain(s))
    }

    pub fn register(
        &self,
        requested: Option<String>,
        session: u64,
        conn_tx: mpsc::Sender<u64>,
    ) -> Result<String, RegisterError> {
        let mut tunnels = self.tunnels.lock().unwrap();
        let name = match requested {
            Some(name) => {
                let name = name.to_ascii_lowercase();
                if !mtunnel_proto::is_valid_subdomain(&name) {
                    return Err(RegisterError::Invalid(format!(
                        "invalid subdomain {name:?}: use 1-63 characters of a-z, 0-9 and '-'"
                    )));
                }
                if self.reserved.contains(&name) {
                    return Err(RegisterError::Invalid(format!(
                        "subdomain {name:?} is reserved"
                    )));
                }
                if tunnels.contains_key(&name) {
                    return Err(RegisterError::Taken(format!(
                        "subdomain {name:?} is already in use"
                    )));
                }
                name
            }
            None => loop {
                let name = random_name();
                if !tunnels.contains_key(&name) && !self.reserved.contains(&name) {
                    break name;
                }
            },
        };
        tunnels.insert(name.clone(), Tunnel { session, conn_tx });
        Ok(name)
    }

    /// Remove a tunnel, but only if it still belongs to `session`
    /// (a reconnecting client may already have re-registered the name).
    pub fn unregister(&self, name: &str, session: u64) {
        let mut tunnels = self.tunnels.lock().unwrap();
        if tunnels.get(name).is_some_and(|t| t.session == session) {
            tunnels.remove(name);
        }
    }
}

fn random_name() -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    // Start with a letter so names never look like numbers.
    let first = CHARS[rng.random_range(0..26)] as char;
    std::iter::once(first)
        .chain((0..9).map(|_| CHARS[rng.random_range(0..CHARS.len())] as char))
        .collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
