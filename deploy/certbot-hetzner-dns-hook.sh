#!/usr/bin/env bash
# certbot DNS-01 hook for Hetzner Cloud DNS (https://docs.hetzner.cloud/reference/cloud#zones).
#
# Wildcard certificates need a DNS-01 challenge. This hook creates and removes
# the _acme-challenge TXT record through the Hetzner Cloud API:
#
#   certbot certonly --manual --preferred-challenges dns \
#     --manual-auth-hook    "/etc/letsencrypt/hetzner/certbot-hetzner-dns-hook.sh auth" \
#     --manual-cleanup-hook "/etc/letsencrypt/hetzner/certbot-hetzner-dns-hook.sh cleanup" \
#     -d '*.tunnel.example.com' --cert-name tunnel.example.com
#
# certbot saves the hooks in the renewal config, so `certbot renew` runs unattended.
#
# Configuration:
#   HCLOUD_TOKEN  Hetzner Cloud API token with read/write access, either set in
#                 the environment or in $HETZNER_ENV
#   HETZNER_ENV   file to source (default /etc/letsencrypt/hetzner/env, mode 600):
#                   HCLOUD_TOKEN=...
#   HETZNER_WAIT  seconds to wait for the record on all nameservers (default 150)
#
# The zone is detected from DNS, so this works whether the domain is a zone of
# its own (tunnel.example.com) or a name inside a parent zone (example.com).
# Requires curl (7.76+), jq and dig.
set -euo pipefail

die() { echo "certbot-hetzner-dns-hook: $*" >&2; exit 1; }

for cmd in curl jq dig; do
  command -v "$cmd" >/dev/null || die "$cmd is required"
done

ENV_FILE="${HETZNER_ENV:-/etc/letsencrypt/hetzner/env}"
if [[ -r "$ENV_FILE" ]]; then
  # shellcheck source=/dev/null
  source "$ENV_FILE"
fi
[[ -n "${HCLOUD_TOKEN:-}" ]] || die "HCLOUD_TOKEN is not set (environment or $ENV_FILE)"

case "${1:-}" in
  auth|cleanup) ;;
  *) echo "usage: $0 auth|cleanup  (run by certbot as --manual-auth-hook / --manual-cleanup-hook)" >&2; exit 2 ;;
esac
[[ -n "${CERTBOT_DOMAIN:-}" && -n "${CERTBOT_VALIDATION:-}" ]] || die "must be run by certbot"

# certbot passes the domain without the "*." prefix.
FQDN="_acme-challenge.${CERTBOT_DOMAIN}"

# The SOA record comes back in the answer section for a zone apex, and in the
# authority section for a name inside a zone.
ZONE=$(dig +noall +answer +authority SOA "$CERTBOT_DOMAIN" \
  | awk '$4 == "SOA" { sub(/\.$/, "", $1); print $1; exit }')
[[ -n "$ZONE" ]] || die "could not determine the DNS zone of ${CERTBOT_DOMAIN}"
NAME="${FQDN%."${ZONE}"}"   # e.g. "_acme-challenge" or "_acme-challenge.tunnel"

API="https://api.hetzner.cloud/v1/zones/${ZONE}/rrsets/${NAME}/TXT/actions"
RECORD=$(jq -n --arg v "\"${CERTBOT_VALIDATION}\"" '{value: $v}')   # TXT values must be quoted

call() {
  local resp
  resp=$(curl -sS --fail-with-body -X POST "${API}/$1" \
    -H "Authorization: Bearer ${HCLOUD_TOKEN}" \
    -H "Content-Type: application/json" \
    -d "$2") || { echo "Hetzner API $1 failed for ${NAME} in zone ${ZONE}: ${resp}" >&2; return 1; }
}

# Let's Encrypt may query any authoritative nameserver, so wait for all of them.
wait_for_propagation() {
  local ns out ok deadline=$((SECONDS + ${HETZNER_WAIT:-150}))
  local -a nameservers
  mapfile -t nameservers < <(dig +short NS "$ZONE")
  [[ ${#nameservers[@]} -gt 0 ]] || die "no nameservers found for ${ZONE}"
  while (( SECONDS < deadline )); do
    ok=1
    for ns in "${nameservers[@]}"; do
      out=$(dig +short TXT "$FQDN" "@${ns}") || true
      grep -qF -- "$CERTBOT_VALIDATION" <<<"$out" || { ok=0; break; }
    done
    (( ok )) && return 0
    sleep 5
  done
  die "TXT record ${FQDN} did not reach all nameservers (${nameservers[*]})"
}

case "$1" in
  auth)
    # add_records (not set_records): certbot may validate several values for
    # one name, e.g. with both -d '*.example.com' -d example.com.
    call add_records "$(jq -n --argjson r "$RECORD" '{records: [$r], ttl: 60}')"
    wait_for_propagation ;;
  cleanup)
    call remove_records "$(jq -n --argjson r "$RECORD" '{records: [$r]}')" || true ;;
esac
