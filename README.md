# mtunnel

**A self-hosted ngrok alternative, written in Rust.**

Run `mtunnel 3000` on your machine and your local port is live at
`https://<name>.example.com`, served from your own server with your own
wildcard certificate. No third-party service and no account.

```
 browser ──HTTPS──▶ mtunnel-server :443 ◀──TLS :7835──▶ mtunnel client ──TCP──▶ localhost:3000
                    (*.example.com cert,
                     routes by hostname)
```

## Features

- **HTTPS on your own domain**, using one wildcard certificate (e.g. Let's Encrypt).
- **Named or random subdomains**: `mtunnel myapp=3000` → `https://myapp.example.com`.
- **Several tunnels from one client**: `mtunnel web=3000 api=8080`.
- **Passes requests through unchanged**, so WebSockets, SSE and streaming responses work.
- **Token authentication** for clients.
- **Automatic reconnects** that keep the same URL.
- **Reloads the certificate without a restart**, so tunnels survive renewals.
- **HTTP → HTTPS redirect** on port 80.
- Small static binaries, no runtime dependencies, pure-Rust TLS ([rustls](https://github.com/rustls/rustls)).

## How it works

1. The client opens a TLS **control connection** to the server (port 7835),
   authenticates with a token and is assigned a subdomain.
2. A visitor opens `https://myapp.example.com`. The server terminates TLS with
   the wildcard certificate and finds the tunnel from the hostname the browser
   sent in the TLS handshake (SNI).
3. The server tells the client about the visitor over the control connection.
   The client opens a new TLS **data connection** to the server and connects to
   the local port. The server then joins the visitor and the data connection
   and copies bytes both ways.

The server and client check each other every 20 seconds. A silent connection
is dropped after 60 seconds and the client reconnects with backoff.

## Installation

You need a Rust toolchain ([rustup.rs](https://rustup.rs)).

```sh
git clone https://github.com/MichaelAnckaert/mtunnel.git
cd mtunnel
cargo build --release
```

This produces two binaries:

| Binary | Runs on | Purpose |
|--------|---------|---------|
| `target/release/mtunnel-server` | your public server | serves tunnels over HTTPS |
| `target/release/mtunnel` | your machine | exposes local ports |

Or install them into `~/.cargo/bin`:

```sh
cargo install --path crates/server   # on the server
cargo install --path crates/client   # on your machine
```

## Server setup

### 1. DNS

Create a wildcard record pointing at your server:

```
*.example.com.   A      203.0.113.10
*.example.com.   AAAA   2001:db8::10      ; optional
```

Clients connect to a name under the wildcard, such as `tunnel.example.com`.
That name is reserved by default, so no tunnel can claim it.

### 2. Wildcard certificate

Let's Encrypt only issues wildcard certificates through a DNS-01 challenge.
With certbot and your DNS provider's plugin (Cloudflare shown here):

```sh
certbot certonly --dns-cloudflare \
  --dns-cloudflare-credentials ~/.secrets/cloudflare.ini \
  -d '*.example.com'
```

**Hetzner DNS** has no certbot plugin. Use
[`deploy/certbot-hetzner-dns-hook.sh`](deploy/certbot-hetzner-dns-hook.sh)
with certbot's manual mode instead. It creates the TXT record through the
Hetzner Cloud API, works out the zone by itself (`tunnel.example.com` may be
its own zone or a name inside `example.com`), and waits until every
nameserver serves the record. It needs `curl`, `jq` and `dig`.

```sh
install -d -m 700 /etc/letsencrypt/hetzner
install -m 700 deploy/certbot-hetzner-dns-hook.sh /etc/letsencrypt/hetzner/
echo "HCLOUD_TOKEN=<read/write API token>" > /etc/letsencrypt/hetzner/env
chmod 600 /etc/letsencrypt/hetzner/env

certbot certonly --manual --preferred-challenges dns \
  --manual-auth-hook    "/etc/letsencrypt/hetzner/certbot-hetzner-dns-hook.sh auth" \
  --manual-cleanup-hook "/etc/letsencrypt/hetzner/certbot-hetzner-dns-hook.sh cleanup" \
  -d '*.tunnel.example.com' --cert-name tunnel.example.com
```

Add `--test-cert` while you experiment, to use the Let's Encrypt staging
environment. Staging certificates are **not trusted** by browsers or the
mtunnel client (`UnknownIssuer`). When you switch to production, run the
command again without `--test-cert` and with `--force-renewal`.

Any PEM certificate chain and private key work (RSA, ECDSA or Ed25519).

### 3. Run the server

```sh
mtunnel-server \
  --domain example.com \
  --cert /etc/letsencrypt/live/example.com/fullchain.pem \
  --key  /etc/letsencrypt/live/example.com/privkey.pem \
  --token "$(openssl rand -hex 32)"
```

Open these ports in your firewall:

| Port | Purpose | Flag |
|------|---------|------|
| 443  | public HTTPS | `--https-addr` |
| 80   | redirect to HTTPS (optional) | `--http-addr`, or turn off with `--no-http` |
| 7835 | client connections | `--control-addr` |

### Server options

Every option can also be set through an environment variable.

| Flag | Environment | Default | Description |
|------|-------------|---------|-------------|
| `--domain` | `MTUNNEL_DOMAIN` | *required* | Base domain; tunnels live at `<name>.<domain>` |
| `--cert` | `MTUNNEL_CERT` | *required* | PEM certificate chain for `*.<domain>` |
| `--key` | `MTUNNEL_KEY` | *required* | PEM private key |
| `--token` | `MTUNNEL_TOKENS` | none | Allowed client tokens. Repeat the flag, or comma-separate in the env var |
| `--https-addr` | `MTUNNEL_HTTPS_ADDR` | `0.0.0.0:443` | Public HTTPS listener |
| `--http-addr` | `MTUNNEL_HTTP_ADDR` | `0.0.0.0:80` | HTTP redirect listener |
| `--no-http` | `MTUNNEL_NO_HTTP` | off | Turn off the HTTP listener |
| `--control-addr` | `MTUNNEL_CONTROL_ADDR` | `0.0.0.0:7835` | Listener for clients |
| `--reserved` | `MTUNNEL_RESERVED` | `www,tunnel,api,mail,admin` | Subdomains clients can't claim |
| `--public-port` | `MTUNNEL_PUBLIC_PORT` | HTTPS listen port | Port shown in URLs, when it differs from the listen port (e.g. behind NAT) |
| `--cert-reload-secs` | `MTUNNEL_CERT_RELOAD_SECS` | `3600` | How often the certificate is re-read from disk |

> **Warning:** without `--token`, anyone who can reach the server can open
> tunnels on your domain. The server logs a warning at startup.

### Certificate renewal

The server re-reads the certificate every hour and on `SIGHUP`. Existing
tunnels stay connected. To apply a renewal right away, add a certbot deploy hook:

```sh
# /etc/letsencrypt/renewal-hooks/deploy/mtunnel.sh
#!/bin/sh
systemctl kill -s HUP mtunnel-server
```

When running behind nginx, use [`deploy/certbot-deploy-hook.sh`](deploy/certbot-deploy-hook.sh)
instead; it reloads nginx too.

## Deployment behind nginx (recommended if you already run a web server)

If nginx already owns ports 80 and 443, let it handle `*.tunnel.example.com`
and pass the traffic on to mtunnel-server on `127.0.0.1:8443`. Your other sites
are unaffected. As a bonus, visitors get HTTP/2 and your apps receive
`X-Forwarded-For` / `X-Forwarded-Proto` headers.

The [`deploy/`](deploy/) folder has everything you need:

| File | Install as |
|------|------------|
| [`nginx/mtunnel.conf`](deploy/nginx/mtunnel.conf) | `/etc/nginx/conf.d/mtunnel.conf` |
| [`mtunnel-server.env.example`](deploy/mtunnel-server.env.example) | `/etc/mtunnel/mtunnel-server.env` |
| [`mtunnel-server.sh`](deploy/mtunnel-server.sh) | `/usr/local/bin/mtunnel-server.sh` (startup script: checks the config, then starts the server) |
| [`mtunnel-server.service`](deploy/mtunnel-server.service) | `/etc/systemd/system/mtunnel-server.service` |
| [`certbot-deploy-hook.sh`](deploy/certbot-deploy-hook.sh) | `/etc/letsencrypt/renewal-hooks/deploy/mtunnel.sh` |
| [`certbot-hetzner-dns-hook.sh`](deploy/certbot-hetzner-dns-hook.sh) | `/etc/letsencrypt/hetzner/` (only for Hetzner DNS, see [Wildcard certificate](#2-wildcard-certificate)) |

Replace `tunnel.example.com` with your domain, then run, as root, from the repository:

```sh
DOMAIN=tunnel.example.com

# Binary and startup script
install -m 755 target/release/mtunnel-server deploy/mtunnel-server.sh /usr/local/bin/

# Service user that can read the certificates (Debian's ssl-cert group)
useradd --system --no-create-home --shell /usr/sbin/nologin mtunnel
chgrp -R ssl-cert /etc/letsencrypt/live /etc/letsencrypt/archive
chmod -R g+rX /etc/letsencrypt/live /etc/letsencrypt/archive

# Configuration (then set MTUNNEL_TOKENS in it)
install -d -m 750 -g mtunnel /etc/mtunnel
sed "s/tunnel.example.com/$DOMAIN/g" deploy/mtunnel-server.env.example \
  | install -m 640 -g mtunnel /dev/stdin /etc/mtunnel/mtunnel-server.env
editor /etc/mtunnel/mtunnel-server.env

# nginx
sed "s/tunnel.example.com/$DOMAIN/g" deploy/nginx/mtunnel.conf > /etc/nginx/conf.d/mtunnel.conf
nginx -t && systemctl reload nginx

# Service and renewal hook
install -m 644 deploy/mtunnel-server.service /etc/systemd/system/
install -m 755 deploy/certbot-deploy-hook.sh /etc/letsencrypt/renewal-hooks/deploy/mtunnel.sh
systemctl daemon-reload
systemctl enable --now mtunnel-server
journalctl -u mtunnel-server -f
```

Open port 7835 (client connections) in your firewall. Ports 80 and 443 stay with nginx.

> **Note:** don't put mtunnel behind an nginx `upstream {}` block with
> `keepalive`. nginx reuses idle upstream connections regardless of SNI, which
> would send requests for one tunnel into another.

## Standalone deployment

Without nginx, mtunnel-server can own ports 80 and 443 itself. Use the same
files, but leave out the nginx config, and in `/etc/mtunnel/mtunnel-server.env`:

```sh
MTUNNEL_HTTPS_ADDR=0.0.0.0:443
MTUNNEL_HTTP_ADDR=0.0.0.0:80
MTUNNEL_NO_HTTP=false
#MTUNNEL_PUBLIC_PORT=     # not needed
```

and let the service bind privileged ports by adding this to `[Service]` in the
unit (`systemctl edit mtunnel-server`):

```ini
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
```

## Client usage

Set the server and token once:

```sh
export MTUNNEL_SERVER=tunnel.example.com
export MTUNNEL_TOKEN=your-token
```

Then expose ports:

```sh
# Random subdomain
mtunnel 3000
# INFO forwarding https://k3j9x0a1bc.example.com -> localhost:3000

# Pick the subdomain
mtunnel myapp=3000
# INFO forwarding https://myapp.example.com -> localhost:3000

# Several tunnels at once, including a service on another host
mtunnel web=3000 api=192.168.1.20:8080
```

Each tunnel is written as `[NAME=]PORT` or `[NAME=]HOST:PORT`. Names may
contain `a-z`, `0-9` and `-`. If a name is already taken, the client keeps
retrying until it becomes free.

If the local service isn't running, visitors get a `502 Bad Gateway` page that
says why, and the client logs a warning.

### Client options

| Flag | Environment | Description |
|------|-------------|-------------|
| `-s, --server` | `MTUNNEL_SERVER` | Server address, `HOST[:PORT]` (default port 7835) |
| `-t, --token` | `MTUNNEL_TOKEN` | Authentication token |
| `--server-name` | `MTUNNEL_SERVER_NAME` | Name to check in the server's certificate. Use it when connecting by IP |
| `--ca` | `MTUNNEL_CA` | Extra CA certificate (PEM) to trust, for servers with a private CA |

Set `RUST_LOG=debug` for logs about each connection (this works for the server too).

## Local testing with a self-signed certificate

You can try the whole setup on one machine:

```sh
# Test CA and a wildcard certificate for *.test.local
openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 7 -subj "/CN=Test CA"
openssl req -newkey rsa:2048 -nodes -keyout key.pem -out req.csr -subj "/CN=*.test.local"
printf "subjectAltName=DNS:*.test.local\nextendedKeyUsage=serverAuth\n" > ext.cnf
openssl x509 -req -in req.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out cert.pem -days 7 -extfile ext.cnf

# Server on unprivileged ports
mtunnel-server --domain test.local --cert cert.pem --key key.pem \
  --https-addr 127.0.0.1:8443 --http-addr 127.0.0.1:8080 --token secret &

# Something to expose, and the client
python3 -m http.server 3000 &
mtunnel -s 127.0.0.1 --server-name tunnel.test.local --ca ca.pem -t secret demo=3000 &

curl --cacert ca.pem --resolve demo.test.local:8443:127.0.0.1 https://demo.test.local:8443/
```

## Limitations

- **HTTP/1.1 only** when standalone (behind nginx, visitors get HTTP/2). The server offers only HTTP/1.1 to browsers, because many
  local dev servers can't handle HTTP/2.
- **No `X-Forwarded-*` headers** when standalone (behind nginx you get them). Requests reach your app unchanged. The `Host`
  header is the public hostname and the source address is the client's
  connection.
- **One TLS handshake per visitor connection** between client and server.
  Keep-alive spreads the cost; sharing connections is on the roadmap.
- **HTTP(S) only.** There are no raw TCP tunnels.

## Project layout

```
crates/proto    wire protocol (length-prefixed JSON frames) and shared helpers
crates/server   mtunnel-server: hostname routing, control sessions, cert reload, HTTP redirect
crates/client   mtunnel: CLI, reconnect loop, local forwarding
deploy/         nginx config, startup script, systemd unit, certbot hooks
```

## Development

```sh
cargo test
cargo clippy --all-targets
cargo fmt
```

Contributions are welcome. Please open an issue to discuss larger changes
before you send a pull request.

## License

Copyright (C) 2026 Michael Anckaert

mtunnel is free software: you can redistribute it and/or modify it under the
terms of the **GNU Affero General Public License** as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version. See [LICENSE](LICENSE) for the full text.

If you run a modified version of mtunnel as a network service, the AGPL
requires you to offer its source code to the users of that service.
