#!/usr/bin/env bash
# Start mtunnel-server with settings from an env file.
#
#   mtunnel-server.sh [extra mtunnel-server flags]
#
# MTUNNEL_ENV  env file (default /etc/mtunnel/mtunnel-server.env)
# MTUNNEL_BIN  server binary (default: /usr/local/bin/mtunnel-server, else $PATH)
#
# Checks the configuration first so mistakes give a clear error instead of a
# crash loop, then execs the server. The server keeps this PID, so systemd's
# ExecReload (SIGHUP, which reloads the certificate) reaches it.
set -euo pipefail

die() { echo "mtunnel-server.sh: $*" >&2; exit 1; }

ENV_FILE="${MTUNNEL_ENV:-/etc/mtunnel/mtunnel-server.env}"
[[ -r "$ENV_FILE" ]] || die "cannot read config $ENV_FILE"
set -a
# shellcheck source=/dev/null
source "$ENV_FILE"
set +a

BIN="${MTUNNEL_BIN:-/usr/local/bin/mtunnel-server}"
if [[ ! -x "$BIN" ]]; then
  BIN=$(command -v mtunnel-server) || die "mtunnel-server binary not found (set MTUNNEL_BIN)"
fi

[[ -n "${MTUNNEL_DOMAIN:-}" ]] || die "MTUNNEL_DOMAIN is not set in $ENV_FILE"
for var in MTUNNEL_CERT MTUNNEL_KEY; do
  file="${!var:-}"
  [[ -n "$file" ]] || die "$var is not set in $ENV_FILE"
  [[ -r "$file" ]] || die "$var=$file is not readable by user $(id -un)"
done

case ",${MTUNNEL_TOKENS:-}," in
  ,,) die "MTUNNEL_TOKENS is empty: anyone could open tunnels. Set at least one token." ;;
  *,change-me,*) die "MTUNNEL_TOKENS still contains the placeholder 'change-me'" ;;
esac

exec "$BIN" "$@"
