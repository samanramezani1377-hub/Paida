#!/usr/bin/env bash
# Refresh Paida's host-level operational helpers without changing the app release,
# touching crawl/media data, or restarting the running service.
# Run once on an existing VPS after this change reaches main:
#   curl -fsSL https://raw.githubusercontent.com/samanramezani1377-hub/Paida/main/deploy/refresh-tools.sh | sudo bash
set -euo pipefail
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }

REPO=${PAIDA_REPO:-samanramezani1377-hub/Paida}
ENV_FILE=${PAIDA_ENV_FILE:-/etc/paida/paida.env}
RAW="https://raw.githubusercontent.com/$REPO/main/deploy"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

id paida >/dev/null 2>&1 || { echo "Paida service user does not exist; run deploy/install.sh first" >&2; exit 1; }
install -d -o root -g root -m 755 /usr/local/sbin
install -d -o root -g root -m 755 /etc/systemd/system
install -d -o root -g root -m 755 /etc/sudoers.d

for f in paida-update paida-job paida-data paida-data-panel paida-transfer paida-media-data paida.service sudoers-paida paida.env.example paida-images-crawl.service; do
  curl -fsSL "$RAW/$f" -o "$TMP/$f"
done

for f in paida-update paida-job paida-data paida-data-panel paida-transfer paida-media-data; do
  bash -n "$TMP/$f"
done
visudo -cf "$TMP/sudoers-paida" >/dev/null

install -m 755 -o root -g root "$TMP/paida-update" /usr/local/sbin/paida-update
install -m 755 -o root -g root "$TMP/paida-job" /usr/local/sbin/paida-job
install -m 755 -o root -g root "$TMP/paida-data" /usr/local/sbin/paida-data
install -m 755 -o root -g root "$TMP/paida-data-panel" /usr/local/sbin/paida-data-panel
install -m 755 -o root -g root "$TMP/paida-transfer" /usr/local/sbin/paida-transfer
install -m 755 -o root -g root "$TMP/paida-media-data" /usr/local/sbin/paida-media-data
cat > "$TMP/paida-sync" <<'WRAPPER'
#!/usr/bin/env bash
ENV_FILE=${PAIDA_ENV_FILE:-/etc/paida/paida.env}
[[ -f "$ENV_FILE" ]] && . "$ENV_FILE"
tool=${PAIDA_ROOT:-/opt/paida}/current/ops/paida-sync
[[ -x "$tool" ]] || { echo "error: the current release has no Delta tools; run: paida-update apply latest" >&2; exit 1; }
exec "$tool" "$@"
WRAPPER
install -m 755 -o root -g root "$TMP/paida-sync" /usr/local/sbin/paida-sync
install -m 644 -o root -g root "$TMP/paida.service" /etc/systemd/system/paida.service
install -m 644 -o root -g root "$TMP/paida-images-crawl.service" /etc/systemd/system/paida-images-crawl.service
install -m 440 -o root -g root "$TMP/sudoers-paida" /etc/sudoers.d/paida

if [[ ! -f "$ENV_FILE" ]]; then
  install -m 640 -o root -g paida "$TMP/paida.env.example" "$ENV_FILE"
else
  python3 - "$ENV_FILE" <<'PY'
import grp, os, sys, tempfile
path = sys.argv[1]
with open(path, encoding="utf-8") as f:
    lines = f.read().splitlines()
key = "PAIDA_IMAGES_DATA_DIR"
found = False
out = []
for line in lines:
    if line.startswith(key + "="):
        if not found:
            value = line.split("=", 1)[1].strip()
            out.append(line if value else key + "=/var/lib/paida")
            found = True
        # Keep the first explicit non-empty custom path; drop duplicate keys.
    else:
        out.append(line)
if not found:
    out.append(key + "=/var/lib/paida")
fd, tmp = tempfile.mkstemp(prefix=".paida-env.", dir=os.path.dirname(path) or ".")
try:
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write("\n".join(out) + "\n")
    os.chmod(tmp, 0o640)
    os.chown(tmp, 0, grp.getgrnam("paida").gr_gid)
    os.replace(tmp, path)
finally:
    if os.path.exists(tmp):
        os.unlink(tmp)
PY
fi

systemctl daemon-reload
echo "Paida operational tools refreshed. The application service was not restarted and data was not modified."
