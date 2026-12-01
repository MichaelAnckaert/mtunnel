//! Public HTTPS side: terminate TLS, route by SNI, splice to a client data connection.

use anyhow::Result;
use mtunnel_proto::{http_error, HANDSHAKE_TIMEOUT};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc::error::TrySendError, oneshot};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info};

use crate::state::State;

/// How long a visitor waits for the client to open a data connection.
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn handle(
    state: Arc<State>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    peer: SocketAddr,
) -> Result<()> {
    let mut visitor = timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await??;

    let host = visitor
        .get_ref()
        .1
        .server_name()
        .map(|h| h.to_ascii_lowercase())
        .unwrap_or_default();
    let Some(subdomain) = state.subdomain_of(&host).map(str::to_owned) else {
        http_error(&mut visitor, "404 Not Found", "mtunnel: unknown host\n").await;
        return Ok(());
    };

    let conn_tx = state
        .tunnels
        .lock()
        .unwrap()
        .get(&subdomain)
        .map(|t| t.conn_tx.clone());
    let Some(conn_tx) = conn_tx else {
        let body = format!("mtunnel: no tunnel is running at {host}\n");
        http_error(&mut visitor, "404 Not Found", &body).await;
        return Ok(());
    };

    let id = rand::random::<u64>();
    let (tx, rx) = oneshot::channel();
    state.pending.lock().unwrap().insert(id, tx);

    let failure = match conn_tx.try_send(id) {
        Ok(()) => None,
        Err(TrySendError::Full(_)) => {
            Some(("503 Service Unavailable", "mtunnel: tunnel is overloaded\n"))
        }
        Err(TrySendError::Closed(_)) => Some(("502 Bad Gateway", "mtunnel: tunnel went away\n")),
    };
    let data = match failure {
        Some(f) => Err(f),
        None => match timeout(CLIENT_CONNECT_TIMEOUT, rx).await {
            Ok(Ok(data)) => Ok(data),
            _ => Err((
                "502 Bad Gateway",
                "mtunnel: tunnel client did not respond\n",
            )),
        },
    };
    let mut data = match data {
        Ok(data) => data,
        Err((status, body)) => {
            state.pending.lock().unwrap().remove(&id);
            http_error(&mut visitor, status, body).await;
            return Ok(());
        }
    };

    debug!(%peer, %host, "proxying");
    let (up, down) = tokio::io::copy_bidirectional(&mut visitor, &mut data).await?;
    info!(%peer, %host, bytes_in = up, bytes_out = down, "connection closed");
    Ok(())
}
