//! Client side of the server: control sessions and data connections.

use anyhow::{bail, Result};
use mtunnel_proto::{
    read_msg, write_msg, ClientMsg, ServerMsg, HANDSHAKE_TIMEOUT, IDLE_TIMEOUT, PING_INTERVAL,
    PROTOCOL_VERSION,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::state::{DataStream, RegisterError, State};

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn handle(
    state: Arc<State>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    peer: SocketAddr,
) -> Result<()> {
    let mut stream = timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await??;
    let first: ClientMsg = timeout(HANDSHAKE_TIMEOUT, read_msg(&mut stream)).await??;
    match first {
        ClientMsg::Hello {
            version,
            token,
            subdomain,
        } => session(state, stream, peer, version, token, subdomain).await,
        ClientMsg::Accept { id } => {
            let waiter = state.pending.lock().unwrap().remove(&id);
            match waiter {
                // If the visitor already gave up, the stream is just dropped.
                Some(tx) => {
                    let _ = tx.send(stream);
                }
                None => debug!(%peer, id, "data connection for unknown id"),
            }
            Ok(())
        }
        ClientMsg::Pong => bail!("unexpected first message"),
    }
}

async fn session(
    state: Arc<State>,
    mut stream: DataStream,
    peer: SocketAddr,
    version: u32,
    token: Option<String>,
    requested: Option<String>,
) -> Result<()> {
    if version != PROTOCOL_VERSION {
        let message =
            format!("protocol version {version} not supported (server speaks {PROTOCOL_VERSION})");
        return refuse(stream, message, false).await;
    }
    if !state.check_token(token.as_deref()) {
        warn!(%peer, "rejected client: invalid token");
        return refuse(stream, "invalid token".into(), false).await;
    }

    let session_id = rand::random::<u64>();
    let (conn_tx, mut conn_rx) = mpsc::channel(256);
    let name = match state.register(requested, session_id, conn_tx) {
        Ok(name) => name,
        Err(RegisterError::Invalid(m)) => return refuse(stream, m, false).await,
        Err(RegisterError::Taken(m)) => return refuse(stream, m, true).await,
    };
    let url = state.url_for(&name);
    info!(%peer, %url, "tunnel opened");

    let result = async {
        write_msg(
            &mut stream,
            &ServerMsg::Ready {
                subdomain: name.clone(),
                url: url.clone(),
            },
        )
        .await?;

        let (mut rd, mut wr) = tokio::io::split(stream);
        // read_msg isn't cancel-safe, so reads live in their own task rather than in select!.
        let mut reader = tokio::spawn(async move {
            loop {
                match timeout(IDLE_TIMEOUT, read_msg::<_, ClientMsg>(&mut rd)).await {
                    Ok(Ok(ClientMsg::Pong)) => {}
                    Ok(Ok(other)) => debug!("ignoring unexpected {other:?}"),
                    Ok(Err(e)) => return anyhow::Error::from(e),
                    Err(_) => return anyhow::anyhow!("client idle timeout"),
                }
            }
        });

        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await;
        let res: Result<()> = loop {
            let msg = tokio::select! {
                r = &mut reader => break Err(r.map_err(anyhow::Error::from).unwrap_or_else(|e| e)),
                Some(id) = conn_rx.recv() => ServerMsg::Connection { id },
                _ = ping.tick() => ServerMsg::Ping,
            };
            match timeout(WRITE_TIMEOUT, write_msg(&mut wr, &msg)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => break Err(e.into()),
                Err(_) => break Err(anyhow::anyhow!("write timeout")),
            }
        };
        reader.abort();
        res
    }
    .await;

    state.unregister(&name, session_id);
    match &result {
        Err(e) => info!(%peer, %url, "tunnel closed: {e:#}"),
        Ok(()) => info!(%peer, %url, "tunnel closed"),
    }
    Ok(())
}

async fn refuse(mut stream: DataStream, message: String, retry: bool) -> Result<()> {
    write_msg(&mut stream, &ServerMsg::Error { message, retry }).await?;
    Ok(())
}
