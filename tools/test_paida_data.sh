#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/bin" "$TMP/data/index3" "$TMP/image-root/images/index-v2" "$TMP/image-root/images/video-index-v2"
printf 'index shard\n' > "$TMP/data/index3/segment"
printf 'built\n' > "$TMP/data/index3.built"
printf '{"index":1}\n' > "$TMP/image-root/images/index-v2/meta.json"
printf '{"index":1}\n' > "$TMP/image-root/images/video-index-v2/meta.json"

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
export PAIDA_IMAGES_DATA_DIR="$TMP/image-root"
export PAIDA_SNAPSHOT_DIR="$TMP/snapshots"
export PAIDA_DATA_LOCK="$TMP/data.lock"
export PAIDA_SERVICE=paida.service

python3 - "$TMP/data/paida.db" "$TMP/image-root/images/images.db" <<'PY'
import sqlite3,sys
main=sqlite3.connect(sys.argv[1])
main.executescript("""
CREATE TABLE urls(url TEXT PRIMARY KEY);
CREATE TABLE hosts(host TEXT PRIMARY KEY);
INSERT INTO urls VALUES('https://main-before.ir/');
INSERT INTO hosts VALUES('main-before.ir');
""")
main.commit(); main.close()

media=sqlite3.connect(sys.argv[2])
media.executescript("""
CREATE TABLE pages(url TEXT PRIMARY KEY);
CREATE TABLE images(image_url TEXT, page_url TEXT);
CREATE TABLE videos(video_url TEXT, page_url TEXT);
CREATE TABLE imports(producer TEXT, version INTEGER);
CREATE TABLE producer_state(producer TEXT, last_version INTEGER);
CREATE TABLE changes(id INTEGER PRIMARY KEY, producer TEXT, record_json TEXT);
CREATE TABLE video_changes(id INTEGER PRIMARY KEY, producer TEXT, record_json TEXT);
INSERT INTO pages VALUES('https://media-before.ir/');
INSERT INTO images VALUES('https://cdn.ir/before.jpg','https://media-before.ir/');
INSERT INTO videos VALUES('https://cdn.ir/before.mp4','https://media-before.ir/');
""")
media.commit(); media.close()
PY

bash "$ROOT/deploy/paida-data" snapshot ci-media-rollback
python3 - "$TMP/data/paida.db" "$TMP/image-root/images/images.db" <<'PY'
import sqlite3,sys
main=sqlite3.connect(sys.argv[1])
main.execute("INSERT INTO urls VALUES('https://main-after.ir/')")
main.commit(); main.close()
media=sqlite3.connect(sys.argv[2])
media.execute("DELETE FROM images")
media.execute("DELETE FROM videos")
media.execute("INSERT INTO images VALUES('https://cdn.ir/after.jpg','https://media-after.ir/')")
media.commit(); media.close()
PY

bash "$ROOT/deploy/paida-data" rollback ci-media-rollback

python3 - "$TMP/data/paida.db" "$TMP/image-root/images/images.db" "$TMP/snapshots" <<'PY'
import sqlite3,sys,pathlib
main=sqlite3.connect(sys.argv[1])
urls={r[0] for r in main.execute("SELECT url FROM urls")}
assert urls=={"https://main-before.ir/"},urls
media=sqlite3.connect(sys.argv[2])
images={r[0] for r in media.execute("SELECT image_url FROM images")}
videos={r[0] for r in media.execute("SELECT video_url FROM videos")}
assert images=={"https://cdn.ir/before.jpg"},images
assert videos=={"https://cdn.ir/before.mp4"},videos
snapshots=[p for p in pathlib.Path(sys.argv[3]).iterdir() if p.is_dir()]
assert len(snapshots)==1 and snapshots[0].name.startswith("pre-rollback-"),[p.name for p in snapshots]
print("PAIDA_MEDIA_SNAPSHOT_ROLLBACK=PASS search=restored media=restored one_previous_copy=PASS")
PY
