#!/bin/sh
# certbot deploy hook: load a renewed certificate into nginx and mtunnel-server.
# Install as /etc/letsencrypt/renewal-hooks/deploy/mtunnel.sh (mode 755).
set -e
nginx -t -q && systemctl reload nginx
systemctl reload mtunnel-server
