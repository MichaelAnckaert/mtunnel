mod control;
mod proxy;
mod redirect;
mod state;
mod tls;

use anyhow::{Context, Result};
use clap::Parser;
use rustls::ServerConfig;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{signal, SignalKind};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, warn};

use crate::state::State;
use crate::tls::CertStore;

#[derive(Parser, Debug)]
#[command(
    name = "mtunnel-server",
    version,
    about = "Serve local ports from mtunnel clients behind wildcard HTTPS"
)]
pub struct Args {
    /// Base domain. Tunnels are served at https://<name>.<domain>
    #[arg(long, env = "MTUNNEL_DOMAIN")]
    pub domain: String,

    /// PEM certificate chain for *.<domain> (e.g. Let's Encrypt fullchain.pem)
    #[arg(long, env = "MTUNNEL_CERT")]
    pub cert: PathBuf,

    /// PEM private key for the certificate
    #[arg(long, env = "MTUNNEL_KEY")]
    pub key: PathBuf,

    /// Address for public HTTPS traffic
    #[arg(long, env = "MTUNNEL_HTTPS_ADDR", default_value = "0.0.0.0:443")]
    pub https_addr: SocketAddr,

    /// Address for the plain HTTP -> HTTPS redirect
    #[arg(long, env = "MTUNNEL_HTTP_ADDR", default_value = "0.0.0.0:80")]
    pub http_addr: SocketAddr,

    /// Don't listen for plain HTTP
    #[arg(long, env = "MTUNNEL_NO_HTTP")]
    pub no_http: bool,

    /// Address clients connect to (TLS, same certificate)
    #[arg(long, env = "MTUNNEL_CONTROL_ADDR", default_value_t = SocketAddr::from(([0, 0, 0, 0], mtunnel_proto::DEFAULT_CONTROL_PORT)))]
    pub control_addr: SocketAddr,

    /// Client auth tokens (repeatable, or comma-separated in MTUNNEL_TOKENS).
    /// If none are set, any client may open tunnels.
    #[arg(
        long = "token",
        env = "MTUNNEL_TOKENS",
        value_delimiter = ',',
        hide_env_values = true
    )]
    pub tokens: Vec<String>,

    /// Subdomains clients may not claim
    #[arg(
        long,
        env = "MTUNNEL_RESERVED",
        value_delimiter = ',',
        default_value = "www,tunnel,api,mail,admin"
    )]
    pub reserved: Vec<String>,

    /// HTTPS port shown in public URLs, if it differs from the listen port (e.g. behind NAT)
    #[arg(long, env = "MTUNNEL_PUBLIC_PORT")]
    pub public_port: Option<u16>,

    /// Seconds between certificate reloads from disk (SIGHUP also reloads)
    #[arg(long, env = "MTUNNEL_CERT_RELOAD_SECS", default_value_t = 3600)]
    pub cert_reload_secs: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("crypto provider already installed");

    let args = Args::parse();
    if args.tokens.is_empty() {
        warn!("no --token configured: anyone can open tunnels on this server");
    }

    let certs = Arc::new(CertStore::load(&args.cert, &args.key)?);
    info!(cert = %args.cert.display(), "loaded certificate");
    spawn_cert_reloader(
        certs.clone(),
        Duration::from_secs(args.cert_reload_secs.max(60)),
    )?;

    let mut https_cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(certs.clone());
    // Visitor bytes are passed through untouched, so pin HTTP/1.1: local dev
    // servers rarely speak h2 and the tunnel can't translate between them.
    https_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let https_acceptor = TlsAcceptor::from(Arc::new(https_cfg));

    let control_cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(certs);
    let control_acceptor = TlsAcceptor::from(Arc::new(control_cfg));

    let state = Arc::new(State::new(&args));

    let https = TcpListener::bind(args.https_addr)
        .await
        .with_context(|| format!("binding {}", args.https_addr))?;
    let control = TcpListener::bind(args.control_addr)
        .await
        .with_context(|| format!("binding {}", args.control_addr))?;
    info!(addr = %args.https_addr, domain = %args.domain, "serving HTTPS");
    info!(addr = %args.control_addr, "accepting tunnel clients");

    let mut tasks = tokio::task::JoinSet::new();
    {
        let (state, acceptor) = (state.clone(), https_acceptor);
        tasks.spawn(accept_loop(https, "https", move |tcp, peer| {
            proxy::handle(state.clone(), acceptor.clone(), tcp, peer)
        }));
    }
    {
        let (state, acceptor) = (state.clone(), control_acceptor);
        tasks.spawn(accept_loop(control, "control", move |tcp, peer| {
            control::handle(state.clone(), acceptor.clone(), tcp, peer)
        }));
    }
    if !args.no_http {
        let http = TcpListener::bind(args.http_addr)
            .await
            .with_context(|| format!("binding {}", args.http_addr))?;
        info!(addr = %args.http_addr, "redirecting HTTP to HTTPS");
        let state = state.clone();
        tasks.spawn(accept_loop(http, "http", move |tcp, _| {
            redirect::handle(state.clone(), tcp)
        }));
    }

    tokio::select! {
        _ = tasks.join_next() => anyhow::bail!("listener stopped unexpectedly"),
        _ = tokio::signal::ctrl_c() => info!("shutting down"),
    }
    Ok(())
}

async fn accept_loop<F, Fut>(listener: TcpListener, kind: &'static str, handler: F)
where
    F: Fn(TcpStream, SocketAddr) -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                // Usually EMFILE; back off instead of spinning.
                error!(kind, "accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let fut = handler(tcp, peer);
        tokio::spawn(async move {
            if let Err(e) = fut.await {
                debug!(kind, %peer, "connection ended: {e:#}");
            }
        });
    }
}

fn spawn_cert_reloader(certs: Arc<CertStore>, every: Duration) -> Result<()> {
    let mut hup = signal(SignalKind::hangup())?;
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = hup.recv() => info!("SIGHUP: reloading certificate"),
                _ = tick.tick() => {}
            }
            match certs.reload() {
                Ok(true) => info!("certificate reloaded"),
                Ok(false) => {}
                Err(e) => error!("certificate reload failed, keeping the old one: {e:#}"),
            }
        }
    });
    Ok(())
}
