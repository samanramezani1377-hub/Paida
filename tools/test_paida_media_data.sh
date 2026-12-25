#!/usr/bin/env bash
set -euo pipefail

ROOT=$(mktemp -d /tmp/paida-media-data-test.XXXXXX)
cleanup() { sudo rm -rf -- "$ROOT"; }
trap cleanup EXIT

mkdir -p "$ROOT/images/index-v2" "$ROOT/images/video-index-v2"
python3 - "$ROOT/images/images.db" <<'PY'
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
db.executescript("""
CREATE TABLE images(image_url TEXT, page_url TEXT);
CREATE TABLE videos(video_url TEXT, page_url TEXT);
CREATE TABLE pages(url TEXT PRIMARY KEY);
CREATE TABLE imports(producer TEXT, version INTEGER);
CREATE TABLE producer_state(producer TEXT PRIMARY KEY, last_version INTEGER);
""")
db.commit()
db.close()
PY
printf '{"generation":"one"}\n' > "$ROOT/images/index-v2/meta.json"
printf '{"generation":"one"}\n' > "$ROOT/images/video-index-v2/meta.json"
printf 'one\n' > "$ROOT/images/generation.txt"

run_tool() {
  sudo env \
    PAIDA_MEDIA_DATA_DIR="$ROOT/images" \
    PAIDA_IMAGES_BACKUP_DIR="$ROOT/images-previous" \
    PAIDA_MAINTENANCE_LOCK="$ROOT/maintenance.lock" \
    PAIDA_MEDIA_TEST_MODE=1 \
    bash deploy/paida-media-data "$@"
}

run_tool ensure-backup
test "$(cat "$ROOT/images-previous/generation.txt")" = one
run_tool verify backup
run_tool ensure-backup
test "$(cat "$ROOT/images-previous/generation.txt")" = one

printf 'two\n' > "$ROOT/images/generation.txt"
printf '{"generation":"two"}\n' > "$ROOT/images/index-v2/meta.json"
printf '{"generation":"two"}\n' > "$ROOT/images/video-index-v2/meta.json"
run_tool verify active
# The automatic bootstrap must not overwrite the valid previous generation.
run_tool ensure-backup
test "$(cat "$ROOT/images-previous/generation.txt")" = one
run_tool rollback

test "$(cat "$ROOT/images/generation.txt")" = one
test "$(cat "$ROOT/images-previous/generation.txt")" = two
run_tool verify active
run_tool verify backup
run_tool status
echo "PAIDA_MEDIA_DATA_TEST=PASS snapshot=PASS verify=PASS rollback=PASS two-generations=PASS"
