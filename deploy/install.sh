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

apt-get install -y -qq curl python3 sudo >/dev/null

id paida >/dev/null 2>&1 || useradd --system --home-dir /var/lib/paida --shell /usr/sbin/nologin paida

install -d -o root  -g root  -m 755 /opt/paida /opt/paida/releases
install -d -o root  -g paida -m 750 /etc/paida
install -d -o paida -g paida -m 750 /var/lib/paida /var/lib/paida/data /var/lib/paida/snapshots /var/log/paida
install -d -o paida -g paida -m 700 /var/lib/paida/admin
install -d -o root  -g root  -m 755 /var/lib/paida/update
install -d -o root  -g root  -m 700 /var/lib/paida/data-operations

# Operational helper scripts must stay current even when installing an older
# application release; the binary version is selected separately by paida-update.
ref=main
raw=https://raw.githubusercontent.com/$REPO/$ref/deploy
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
for f in paida-update paida-job paida-data paida-data-panel paida-sync paida.service sudoers-paida paida.env.example; do
  curl -fsSL "$raw/$f" -o "$tmp/$f"
done

install -m 755 -o root -g root "$tmp/paida-update" /usr/local/sbin/paida-update
install -m 755 -o root -g root "$tmp/paida-job" /usr/local/sbin/paida-job
install -m 755 -o root -g root "$tmp/paida-data" /usr/local/sbin/paida-data
install -m 755 -o root -g root "$tmp/paida-data-panel" /usr/local/sbin/paida-data-panel
install -m 755 -o root -g root "$tmp/paida-sync" /usr/local/sbin/paida-sync
install -d -o root -g root -m 755 /usr/local/lib/paida
curl -fsSL "https://raw.githubusercontent.com/$REPO/main/tools/paida_delta_runtime.py" -o "$tmp/paida_delta_runtime.py"
curl -fsSL "https://raw.githubusercontent.com/$REPO/main/tools/test_delta_proposal.py" -o "$tmp/test_delta_proposal.py"
install -m 644 -o root -g root "$tmp/paida_delta_runtime.py" /usr/local/lib/paida/paida_delta_runtime.py
install -m 644 -o root -g root "$tmp/test_delta_proposal.py" /usr/local/lib/paida/test_delta_proposal.py
install -m 644 -o root -g root "$tmp/paida.service" /etc/systemd/system/paida.service
visudo -cf "$tmp/sudoers-paida" >/dev/null
install -m 440 -o root -g root "$tmp/sudoers-paida" /etc/sudoers.d/paida
[[ -f /etc/paida/paida.env ]] || install -m 640 -o root -g paida "$tmp/paida.env.example" /etc/paida/paida.env
systemctl daemon-reload

PAIDA_NO_RESTART=1 /usr/local/sbin/paida-update apply "$WANT"

cat <<MSG

Installed. Next steps:
  1. edit /etc/paida/paida.env   (PAIDA_ADMIN_ALLOWED_CIDRS especially)
  2. put the crawl data in /var/lib/paida/data   (owner paida)
  3. sudo -u paida /opt/paida/current/paida --data /var/lib/paida/data admin-init manager
  4. systemctl enable --now paida
Later versions: paida-update list | apply <tag> | rollback, or the admin panel.
MSG
