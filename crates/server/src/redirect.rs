//! Plain HTTP listener that redirects tunnel hosts to HTTPS.

use anyhow::Result;
use mtunnel_proto::{http_error, HANDSHAKE_TIMEOUT};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::state::State;

const MAX_HEAD: usize = 8 * 1024;

pub async fn handle(state: Arc<State>, mut tcp: TcpStream) -> Result<()> {
    let mut buf = vec![0; MAX_HEAD];
    let mut n = 0;
    let read_head = async {
        while n < buf.len() {
            let read = tcp.read(&mut buf[n..]).await?;
            if read == 0 {
                break;
            }
            n += read;
            if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        anyhow::Ok(())
    };
    timeout(HANDSHAKE_TIMEOUT, read_head).await??;

    let head = String::from_utf8_lossy(&buf[..n]);
    let mut lines = head.split("\r\n");
    let path = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .filter(|p| p.starts_with('/'))
        .unwrap_or("/");
    let host = lines
        .take_while(|l| !l.is_empty())
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("host").then(|| v.trim())
        })
        .map(|h| h.split(':').next().unwrap_or(h).to_ascii_lowercase());

    // Only redirect to hosts we actually serve, so this can't be used as an open redirect.
    let Some(host) = host.filter(|h| state.subdomain_of(h).is_some()) else {
        http_error(&mut tcp, "404 Not Found", "mtunnel: unknown host\n").await;
        return Ok(());
    };
    let port = match state.public_port {
        443 => String::new(),
        p => format!(":{p}"),
    };
    let resp = format!(
        "HTTP/1.1 308 Permanent Redirect\r\nLocation: https://{host}{port}{path}\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    tcp.write_all(resp.as_bytes()).await?;
    tcp.shutdown().await?;
    Ok(())
}
