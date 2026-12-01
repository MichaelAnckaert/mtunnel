//! Wire protocol shared by the mtunnel client and server.
//!
//! Every connection from a client to the server's control port is TLS. The first
//! frame decides what the connection is:
//!
//! * [`ClientMsg::Hello`] opens a **control session**: the server registers a
//!   subdomain and later sends [`ServerMsg::Connection`] for every visitor.
//! * [`ClientMsg::Accept`] opens a **data connection** for one visitor. After the
//!   frame, the connection carries raw bytes between the visitor and the local
//!   service.
//!
//! Frames are a 4-byte big-endian length followed by a JSON body. Frames are read
//! with exact-length reads, so no bytes after a frame are ever over-read; that
//! keeps data connections clean once the handshake frame is consumed.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_CONTROL_PORT: u16 = 7835;
pub const MAX_FRAME: usize = 64 * 1024;

/// How often the server pings an idle control session.
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
/// A control session with no traffic for this long is considered dead.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout for TLS handshakes and the first protocol frame.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Open a control session.
    Hello {
        version: u32,
        token: Option<String>,
        /// Requested subdomain; the server picks a random one when absent.
        subdomain: Option<String>,
    },
    /// Claim the visitor connection announced with [`ServerMsg::Connection`].
    Accept { id: u64 },
    /// Reply to [`ServerMsg::Ping`].
    Pong,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    /// The tunnel is live at `url`.
    Ready {
        subdomain: String,
        url: String,
    },
    /// The session was refused. `retry` says whether reconnecting may succeed.
    Error {
        message: String,
        retry: bool,
    },
    /// A visitor connected; open a data connection with this id.
    Connection {
        id: u64,
    },
    Ping,
}

pub async fn write_msg<W, T>(w: &mut W, msg: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf).await?;
    w.flush().await
}

pub async fn read_msg<R, T>(r: &mut R) -> io::Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let len = r.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// A single DNS label: 1-63 chars of `[a-z0-9-]`, not starting or ending with `-`.
pub fn is_valid_subdomain(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// Write a minimal plain-text HTTP/1.1 response and close the stream.
/// Used for errors the visitor should see (unknown tunnel, local service down).
pub async fn http_error<S: AsyncWrite + Unpin>(stream: &mut S, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subdomains() {
        assert!(is_valid_subdomain("myapp"));
        assert!(is_valid_subdomain("my-app-2"));
        assert!(!is_valid_subdomain(""));
        assert!(!is_valid_subdomain("-app"));
        assert!(!is_valid_subdomain("app-"));
        assert!(!is_valid_subdomain("My"));
        assert!(!is_valid_subdomain("a.b"));
        assert!(!is_valid_subdomain(&"a".repeat(64)));
    }

    #[tokio::test]
    async fn frame_roundtrip_does_not_overread() {
        let mut buf = Vec::new();
        write_msg(&mut buf, &ClientMsg::Accept { id: u64::MAX })
            .await
            .unwrap();
        buf.extend_from_slice(b"GET / HTTP/1.1\r\n");
        let mut r = &buf[..];
        match read_msg(&mut r).await.unwrap() {
            ClientMsg::Accept { id } => assert_eq!(id, u64::MAX),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(r, b"GET / HTTP/1.1\r\n");
    }
}
