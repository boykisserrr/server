#!/usr/bin/env bash
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "This script must run as root." >&2
    exit 1
fi

NGINX_CONF=/etc/nginx/conf.d/recflare-local.conf
CERT=/etc/letsencrypt/live/recrelay.riiileyyy.uk/fullchain.pem
KEY=/etc/letsencrypt/live/recrelay.riiileyyy.uk/privkey.pem

for f in "$CERT" "$KEY"; do
    if [ ! -r "$f" ]; then
        echo "Missing certificate file: $f" >&2
        exit 1
    fi
done

if [ -f "$NGINX_CONF" ]; then
    cp -a "$NGINX_CONF" "$NGINX_CONF.before-https"
fi

cat > "$NGINX_CONF" <<'CONF'
# Local RecFlare Rust server on the bare LAN IP, HTTP and HTTPS.
map $http_upgrade $recflare_conn_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 192.168.1.159:80;
    server_name 192.168.1.159;

    client_max_body_size 64m;

    location / {
        proxy_pass http://127.0.0.1:9000;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $recflare_conn_upgrade;
        proxy_read_timeout 300s;
    }
}

server {
    listen 443 ssl;
    server_name 192.168.1.159;

    ssl_certificate     /etc/letsencrypt/live/recrelay.riiileyyy.uk/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/recrelay.riiileyyy.uk/privkey.pem;

    client_max_body_size 64m;

    location / {
        proxy_pass http://127.0.0.1:9000;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $recflare_conn_upgrade;
        proxy_read_timeout 300s;
    }
}
CONF

if ! nginx -t; then
    if [ -f "$NGINX_CONF.before-https" ]; then
        cp -a "$NGINX_CONF.before-https" "$NGINX_CONF"
    fi
    echo "nginx config test failed; restored the previous config." >&2
    exit 1
fi
systemctl reload nginx

if [ ! -f /etc/nftables.conf.before-recflare-443 ]; then
    cp -a /etc/nftables.conf /etc/nftables.conf.before-recflare-443
fi

python3 - <<'PY'
p = '/etc/nftables.conf'
s = open(p).read()
lines = [
    line for line in s.splitlines(True)
    if 'allow lan port 80 tcp' not in line
    and 'allow lan port 443 tcp' not in line
]
out = []
inserted = False
for line in lines:
    out.append(line)
    if not inserted and 'allow lan port 9000 udp' in line:
        out.append('\t\tip saddr 192.168.1.0/24 tcp dport 80 accept comment "allow lan port 80 tcp"\n')
        out.append('\t\tip saddr 192.168.1.0/24 tcp dport 443 accept comment "allow lan port 443 tcp"\n')
        inserted = True
if not inserted:
    raise SystemExit('could not find the port 9000 rule in /etc/nftables.conf')
open(p, 'w').write(''.join(out))
PY

if nft list chain inet filter input >/dev/null 2>&1; then
    for port in 80 443; do
        if ! nft list chain inet filter input | grep -q "allow lan port $port tcp"; then
            nft "insert rule inet filter input ip saddr 192.168.1.0/24 tcp dport $port accept comment \"allow lan port $port tcp\""
        fi
    done
    echo '--- active firewall rules for ports 80, 443 and 9000 ---'
    nft list chain inet filter input | grep -E 'dport (80|443|9000)' || true
else
    echo 'nftables inet filter table is not loaded; saved the rules for next boot.'
fi

echo '--- HTTPS test on port 443 ---'
curl -ksS --max-time 5 -o /dev/null -w 'https_root_http=%{http_code}\n' https://192.168.1.159/ || true
echo '--- nginx configuration saved ---'
ls -l "$NGINX_CONF"
