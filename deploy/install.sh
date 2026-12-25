#!/usr/bin/env bash
# First-time (or repeat, it is safe) setup of Paida on a Ubuntu server. Run as root:
#   curl -fsSL https://raw.githubusercontent.com/samanramezani1377-hub/Paida/main/deploy/install.sh | sudo bash
#   sudo bash install.sh v0.1.3      # a specific release
# It installs the update tool, the systemd unit and the newest release, but does
# not start Paida: the first administrator must be created first.
set -euo pipefail
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }

REPO=${PAIDA_REPO:-samanramezani1377-hub/Paida}
WANT=${1:-latest}

apt-get install -y -qq curl python3 sudo rsync openssh-client >/dev/null

id paida >/dev/null 2>&1 || useradd --system --home-dir /var/lib/paida --shell /usr/sbin/nologin paida

install -d -o root  -g root  -m 755 /opt/paida /opt/paida/releases
install -d -o root  -g paida -m 750 /etc/paida
install -d -o paida -g paida -m 750 /var/lib/paida /var/lib/paida/snapshots /var/lib/paida/images /var/lib/paida/images/incoming /var/log/paida
[[ -d /var/lib/paida/data-live ]] || install -d -o paida -g paida -m 750 /var/lib/paida/data

# The service reads search-current: it must be a link to real data before the first start.
search=/var/lib/paida/search-current
restart=0
if [[ -d $search && ! -L $search && ! -d /var/lib/paida/data-live ]]; then
  # an empty directory left by an earlier start; kept aside, never deleted
  if systemctl is-active --quiet paida; then restart=1; systemctl stop paida; fi
  mv "$search" "$search.stray-$(date +%s)"
fi
if [[ ! -e $search && ! -L $search ]]; then
  if [[ -d /var/lib/paida/data-live ]]; then ln -s /var/lib/paida/data-live "$search"
  else ln -s /var/lib/paida/data "$search"; fi
fi
install -d -o paida -g paida -m 700 /var/lib/paida/admin
install -d -o root  -g root  -m 755 /var/lib/paida/update
install -d -o root  -g root  -m 700 /var/lib/paida/data-operations

# Operational helper scripts must stay current even when installing an older
# application release; the binary version is selected separately by paida-update.
ref=main
raw=https://raw.githubusercontent.com/$REPO/$ref/deploy
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
for f in paida-update paida-job paida-data paida-data-panel paida-transfer paida-media-data paida.service sudoers-paida paida.env.example paida-images-crawl.service; do
  curl -fsSL "$raw/$f" -o "$tmp/$f"
done

install -m 755 -o root -g root "$tmp/paida-update" /usr/local/sbin/paida-update
install -m 755 -o root -g root "$tmp/paida-job" /usr/local/sbin/paida-job
install -m 755 -o root -g root "$tmp/paida-data" /usr/local/sbin/paida-data
install -m 755 -o root -g root "$tmp/paida-data-panel" /usr/local/sbin/paida-data-panel
install -m 755 -o root -g root "$tmp/paida-transfer" /usr/local/sbin/paida-transfer
install -m 755 -o root -g root "$tmp/paida-media-data" /usr/local/sbin/paida-media-data
# paida-sync belongs to the installed release, so upgrades and rollbacks move it too.
cat > "$tmp/paida-sync" <<'WRAPPER'
#!/usr/bin/env bash
ENV_FILE=${PAIDA_ENV_FILE:-/etc/paida/paida.env}
[[ -f "$ENV_FILE" ]] && . "$ENV_FILE"
tool=${PAIDA_ROOT:-/opt/paida}/current/ops/paida-sync
[[ -x "$tool" ]] || { echo "error: the current release has no Delta tools; run: paida-update apply latest" >&2; exit 1; }
exec "$tool" "$@"
WRAPPER
install -m 755 -o root -g root "$tmp/paida-sync" /usr/local/sbin/paida-sync
install -m 644 -o root -g root "$tmp/paida.service" /etc/systemd/system/paida.service
install -m 644 -o root -g root "$tmp/paida-images-crawl.service" /etc/systemd/system/paida-images-crawl.service
visudo -cf "$tmp/sudoers-paida" >/dev/null
install -m 440 -o root -g root "$tmp/sudoers-paida" /etc/sudoers.d/paida
[[ -f /etc/paida/paida.env ]] || install -m 640 -o root -g paida "$tmp/paida.env.example" /etc/paida/paida.env
if ! grep -q '^PAIDA_IMAGES_DATA_DIR=.' /etc/paida/paida.env; then
  printf '\nPAIDA_IMAGES_DATA_DIR=/var/lib/paida\n' >> /etc/paida/paida.env
  chown root:paida /etc/paida/paida.env
  chmod 640 /etc/paida/paida.env
fi
systemctl daemon-reload

PAIDA_NO_RESTART=1 /usr/local/sbin/paida-update apply "$WANT"
if [[ ! -x /opt/paida/current/ops/paida-sync || ! -f /opt/paida/current/ops/paida_delta_runtime.py || ! -f /opt/paida/current/ops/paida_delta_core.py ]]; then
  echo "error: the selected Release does not include the complete Delta operations bundle (paida-ops.tar.gz)." >&2
  echo "Publish a new Release from the current main branch, then rerun install.sh." >&2
  (( restart == 0 )) || systemctl start paida
  exit 1
fi
(( restart == 0 )) || systemctl start paida

cat <<MSG

Installed. Next steps:
  1. edit /etc/paida/paida.env   (PAIDA_ADMIN_ALLOWED_CIDRS especially)
  2. put the crawl data in /var/lib/paida/data   (owner paida)
  3. sudo -u paida /opt/paida/current/paida --data /var/lib/paida/data admin-init manager
  4. systemctl enable --now paida
Later versions: paida-update list | apply <tag> | rollback, or the admin panel.
MSG
