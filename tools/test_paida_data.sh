#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin" "$TMP/data/index3"
printf 'index shard\n' > "$TMP/data/index3/segment"
printf 'built\n' > "$TMP/data/index3.built"

cat > "$TMP/bin/systemctl" <<'SH'
#!/usr/bin/env bash
case "${1:-}" in
  is-active) exit 1 ;;
  list-units) exit 0 ;;
  *) exit 0 ;;
esac
SH
chmod +x "$TMP/bin/systemctl"
export PATH="$TMP/bin:$PATH"
export PAIDA_DATA_DIR="$TMP/data"
export PAIDA_SNAPSHOT_DIR="$TMP/snapshots"
export PAIDA_DATA_LOCK="$TMP/data.lock"
export PAIDA_SERVICE=paida.service

python3 - "$TMP/data/paida.db" <<'PY'
import sqlite3,sys
main=sqlite3.connect(sys.argv[1])
main.executescript("""
CREATE TABLE urls(url TEXT PRIMARY KEY);
CREATE TABLE hosts(host TEXT PRIMARY KEY);
INSERT INTO urls VALUES('https://main-before.ir/');
INSERT INTO hosts VALUES('main-before.ir');
""")
main.commit(); main.close()
PY

bash "$ROOT/deploy/paida-data" snapshot ci-media-rollback
python3 - "$TMP/data/paida.db" <<'PY'
import sqlite3,sys
main=sqlite3.connect(sys.argv[1])
main.execute("INSERT INTO urls VALUES('https://main-after.ir/')")
main.commit(); main.close()
PY

bash "$ROOT/deploy/paida-data" rollback ci-media-rollback

python3 - "$TMP/data/paida.db" "$TMP/snapshots" <<'PY'
import sqlite3,sys,pathlib
main=sqlite3.connect(sys.argv[1])
urls={r[0] for r in main.execute("SELECT url FROM urls")}
assert urls=={"https://main-before.ir/"},urls
snapshots=[p for p in pathlib.Path(sys.argv[2]).iterdir() if p.is_dir()]
assert len(snapshots)==1 and snapshots[0].name.startswith("pre-rollback-"),[p.name for p in snapshots]
print("PAIDA_DATA_SNAPSHOT_ROLLBACK=PASS search=restored one_previous_copy=PASS")
PY
