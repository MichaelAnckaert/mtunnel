use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use mtunnel_proto::{
    http_error, read_msg, write_msg, ClientMsg, ServerMsg, DEFAULT_CONTROL_PORT, HANDSHAKE_TIMEOUT,
    IDLE_TIMEOUT, PROTOCOL_VERSION,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::{debug, error, info, warn};

#[derive(Parser, Debug)]
#[command(
    name = "mtunnel",
    version,
    about = "Expose local ports at https://<name>.<your-domain>",
    after_help = "Examples:\n  mtunnel 3000\n  mtunnel myapp=3000 api=127.0.0.1:8080"
)]
struct Args {
    /// What to expose: PORT, HOST:PORT, NAME=PORT or NAME=HOST:PORT.
    /// Without NAME the server picks a random subdomain.
    #[arg(required = true, value_parser = parse_spec)]
    tunnels: Vec<Spec>,

    /// Server control address, HOST[:PORT]. HOST must match the server's
    /// certificate, e.g. tunnel.example.com
    #[arg(short, long, env = "MTUNNEL_SERVER")]
    server: String,

    /// Auth token
    #[arg(short, long, env = "MTUNNEL_TOKEN", hide_env_values = true)]
    token: Option<String>,

    /// Name to verify in the server's certificate, when connecting by IP or
    /// through a name the certificate doesn't cover. Defaults to the --server host.
    #[arg(long, env = "MTUNNEL_SERVER_NAME")]
    server_name: Option<String>,

    /// Extra CA certificate (PEM) to trust, for servers with a private CA
    #[arg(long, env = "MTUNNEL_CA")]
    ca: Option<PathBuf>,
}

#[derive(Clone, Debug)]
struct Spec {
    name: Option<String>,
    local: String,
}

fn parse_spec(s: &str) -> Result<Spec, String> {
    let (name, target) = match s.split_once('=') {
        Some((n, t)) => (Some(n.to_ascii_lowercase()), t),
        None => (None, s),
    };
    if let Some(n) = &name {
        if !mtunnel_proto::is_valid_subdomain(n) {
            return Err(format!("invalid name {n:?}: use a-z, 0-9 and '-'"));
        }
    }
    let local = match target.parse::<u16>() {
        Ok(port) => format!("localhost:{port}"),
        Err(_) => match target.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => {
                target.to_string()
            }
            _ => {
                return Err(format!(
                    "invalid target {target:?}: expected PORT or HOST:PORT"
                ))
            }
        },
    };
    Ok(Spec { name, local })
}

/// Errors the server says won't go away by reconnecting (bad token, invalid name).
#[derive(Debug)]
struct Fatal(String);
impl fmt::Display for Fatal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Fatal {}

struct Ctx {
    addr: String,
    server_name: ServerName<'static>,
    connector: TlsConnector,
    token: Option<String>,
}

impl Ctx {
    async fn connect(&self) -> Result<TlsStream<TcpStream>> {
        let tcp = timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(&self.addr))
            .await
            .map_err(|_| anyhow!("timed out connecting to {}", self.addr))?
            .with_context(|| format!("connecting to {}", self.addr))?;
        tcp.set_nodelay(true)?;
        let tls = timeout(
            HANDSHAKE_TIMEOUT,
            self.connector.connect(self.server_name.clone(), tcp),
        )
        .await
        .map_err(|_| anyhow!("TLS handshake with {} timed out", self.addr))?
        .with_context(|| format!("TLS handshake with {}", self.addr))?;
        Ok(tls)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("crypto provider already installed");

    let args = Args::parse();
    let ctx = Arc::new(build_ctx(&args)?);

    let mut tasks = tokio::task::JoinSet::new();
    for spec in args.tunnels {
        tasks.spawn(run_tunnel(ctx.clone(), spec));
    }
    tokio::select! {
        Some(res) = tasks.join_next() => {
            // Tunnels only stop on fatal errors; take the whole client down so it's noticed.
            res??;
            Ok(())
        }
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

fn build_ctx(args: &Args) -> Result<Ctx> {
    let addr = if args.server.contains(':') {
        args.server.clone()
    } else {
        format!("{}:{DEFAULT_CONTROL_PORT}", args.server)
    };
    let host = match &args.server_name {
        Some(name) => name.clone(),
        None => addr
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(&addr)
            .to_string(),
    };
    let server_name =
        ServerName::try_from(host.clone()).map_err(|_| anyhow!("invalid server host {host:?}"))?;

    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(ca) = &args.ca {
        let pem = std::fs::read(ca).with_context(|| format!("reading {}", ca.display()))?;
        for cert in CertificateDer::pem_slice_iter(&pem) {
            let cert = cert.map_err(|e| anyhow!("parsing {}: {e:?}", ca.display()))?;
            roots
                .add(cert)
                .with_context(|| format!("adding CA from {}", ca.display()))?;
        }
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    Ok(Ctx {
        addr,
        server_name,
        connector: TlsConnector::from(Arc::new(config)),
        token: args.token.clone(),
    })
}

async fn run_tunnel(ctx: Arc<Ctx>, spec: Spec) -> Result<()> {
    // Remembers the server-assigned name so reconnects keep the same URL.
    let mut name = spec.name.clone();
    let mut backoff = Duration::from_secs(1);
    loop {
        let mut established = false;
        let err = session(&ctx, &spec, &mut name, &mut established).await;
        if let Some(fatal) = err.downcast_ref::<Fatal>() {
            error!(
                "{} -> {}: {fatal}",
                name.as_deref().unwrap_or("tunnel"),
                spec.local
            );
            return Err(err);
        }
        if established {
            backoff = Duration::from_secs(1);
        }
        warn!(
            "{} disconnected: {err:#}; reconnecting in {}s",
            spec.local,
            backoff.as_secs()
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// Runs one control session; only returns with the reason it ended.
async fn session(
    ctx: &Arc<Ctx>,
    spec: &Spec,
    name: &mut Option<String>,
    established: &mut bool,
) -> anyhow::Error {
    let res: Result<()> = async {
        let mut ctl = ctx.connect().await?;
        let hello = ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: ctx.token.clone(),
            subdomain: name.clone(),
        };
        write_msg(&mut ctl, &hello).await?;

        match timeout(HANDSHAKE_TIMEOUT, read_msg(&mut ctl))
            .await
            .context("server did not answer")??
        {
            ServerMsg::Ready { subdomain, url } => {
                *name = Some(subdomain);
                *established = true;
                info!("forwarding {url} -> {}", spec.local);
            }
            ServerMsg::Error {
                message,
                retry: false,
            } => return Err(Fatal(message).into()),
            ServerMsg::Error {
                message,
                retry: true,
            } => bail!(message),
            other => bail!("unexpected server message {other:?}"),
        }

        loop {
            let msg = timeout(IDLE_TIMEOUT, read_msg(&mut ctl))
                .await
                .map_err(|_| anyhow!("no heartbeat from server"))??;
            match msg {
                ServerMsg::Ping => write_msg(&mut ctl, &ClientMsg::Pong).await?,
                ServerMsg::Connection { id } => {
                    let (ctx, local) = (ctx.clone(), spec.local.clone());
                    tokio::spawn(async move {
                        if let Err(e) = forward(&ctx, id, &local).await {
                            debug!("connection {id:x}: {e:#}");
                        }
                    });
                }
                other => debug!("ignoring unexpected {other:?}"),
            }
        }
    }
    .await;
    res.err().unwrap_or_else(|| anyhow!("session ended"))
}

async fn forward(ctx: &Ctx, id: u64, local_addr: &str) -> Result<()> {
    let mut remote = ctx.connect().await?;
    write_msg(&mut remote, &ClientMsg::Accept { id }).await?;

    let mut local = match timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(local_addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            warn!("can't reach {local_addr}: {e}");
            let body =
                format!("mtunnel: the local service at {local_addr} is not reachable ({e})\n");
            http_error(&mut remote, "502 Bad Gateway", &body).await;
            return Ok(());
        }
        Err(_) => {
            warn!("timed out connecting to {local_addr}");
            let body = format!("mtunnel: timed out connecting to {local_addr}\n");
            http_error(&mut remote, "504 Gateway Timeout", &body).await;
            return Ok(());
        }
    };
    local.set_nodelay(true)?;
    let (up, down) = tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    debug!("connection {id:x} closed ({up} bytes in, {down} bytes out)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs() {
        let s = parse_spec("3000").unwrap();
        assert_eq!((s.name, s.local.as_str()), (None, "localhost:3000"));
        let s = parse_spec("MyApp=127.0.0.1:8080").unwrap();
        assert_eq!(
            (s.name.as_deref(), s.local.as_str()),
            (Some("myapp"), "127.0.0.1:8080")
        );
        assert!(parse_spec("bad name=3000").is_err());
        assert!(parse_spec("app=").is_err());
        assert!(parse_spec("app=host").is_err());
    }
}
