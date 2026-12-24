"""Stops a run from saving data that lost something.

usage: guard.py before   (right after restoring, before paida opens the data)
       guard.py after    (before saving)
"""

import json
import os
import sqlite3
import sys
from pathlib import Path

DB = Path("data/paida.db")
MARK = Path(os.environ.get("RUNNER_TEMP", "/tmp")) / "paida-before.json"
# Pages do leave the store (duplicates, gone, noindex), but never many at once.
PAGES_KEPT = 0.95


def counts(db):
    known, pages = db.execute("SELECT COUNT(*), COUNT(text_z) FROM urls").fetchone()
    return {"known": known, "pages": pages}


def main():
    if sys.argv[1] == "before":
        now = counts(sqlite3.connect(DB)) if DB.exists() else {"known": 0, "pages": 0}
        MARK.write_text(json.dumps(now))
        print(f"::notice::before known={now['known']} pages={now['pages']}")
        return
    before = json.loads(MARK.read_text())
    db = sqlite3.connect(DB)
    check = db.execute("PRAGMA quick_check").fetchone()[0]
    now = counts(db)
    print(f"::notice::after known={now['known']} pages={now['pages']} quick_check={check}")
    # URLs are never deleted, so their number cannot go down.
    if check != "ok" or now["known"] < before["known"] or now["pages"] < before["pages"] * PAGES_KEPT:
        print(f"::error::Data not saved: it lost something (before {before}, after {now}).")
        sys.exit(1)


if __name__ == "__main__":
    main()
