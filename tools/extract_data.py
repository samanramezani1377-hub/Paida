#!/usr/bin/env python3
"""Read-only report of the stored spam and quality scores in data/paida.db.

The database is opened with SQLite mode=ro and query_only enabled. Nothing is
worked out again here: the scores and signals are the ones paida stored.
"""
from __future__ import annotations

import argparse
import csv
import json
import sqlite3
from collections import Counter
from pathlib import Path
from urllib.parse import quote

# Keep in step with src/spam.rs.
THRESHOLD = 70
SITE_SPAM = 25.0
SIGNAL_NAMES = ["host", "title", "betting", "invite", "drugs", "stuffing", "links", "news"]
SITE_COLUMNS = ["host", "spam", "quality", "pages", "trust", "distrust", "copied", "trusted"]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", default="data/paida.db")
    parser.add_argument("--out", default="extraction-report")
    args = parser.parse_args()
    db_path = Path(args.db).resolve()
    if not db_path.is_file():
        raise SystemExit(f"Database not found: {db_path}")
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)

    # URI mode=ro prevents writes at the SQLite connection layer.
    conn = sqlite3.connect("file:" + quote(str(db_path), safe="/") + "?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA query_only=ON")
    tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
    if "site_ratings" not in tables:
        raise SystemExit("No site ratings yet: run Spam Scan first.")

    totals = conn.execute(
        """SELECT COUNT(*) AS known, COUNT(text_z) AS stored,
                  SUM(text_z IS NOT NULL AND score_v IS NOT NULL) AS scored,
                  SUM(text_z IS NOT NULL AND spam >= ?) AS spam
           FROM urls""",
        (THRESHOLD,),
    ).fetchone()
    trusted = {r[0].removeprefix("www.") for r in conn.execute("SELECT host FROM trusted_hosts")}
    sites = [
        {**dict(row), "trusted": row["host"] in trusted}
        for row in conn.execute(
            """SELECT host, spam, quality, pages, trust, distrust, copied
               FROM site_ratings WHERE spam >= ? ORDER BY spam DESC, host""",
            (SITE_SPAM,),
        )
    ]
    with (out / "spam-sites.csv").open("w", newline="", encoding="utf-8-sig") as f:
        writer = csv.DictWriter(f, fieldnames=SITE_COLUMNS)
        writer.writeheader()
        writer.writerows(sites)

    reasons: Counter[str] = Counter()
    exported = 0
    with (out / "spam-pages.jsonl").open("w", encoding="utf-8") as f:
        for row in conn.execute(
            """SELECT url, host, COALESCE(title, '') AS title, spam, quality, signals
               FROM urls WHERE text_z IS NOT NULL AND spam >= ? ORDER BY host, url""",
            (THRESHOLD,),
        ):
            signals = {
                name: round(value / 255, 2)
                for name, value in zip(SIGNAL_NAMES, row["signals"] or b"")
                if value
            }
            reasons.update(name for name in signals if name != "news")
            record = {key: row[key] for key in ("host", "url", "title", "spam", "quality")}
            f.write(json.dumps({**record, "signals": signals}, ensure_ascii=False) + "\n")
            exported += 1

    summary = {
        "known_urls": totals["known"],
        "stored_pages": totals["stored"],
        "scored_pages": totals["scored"] or 0,
        "spam_pages": totals["spam"] or 0,
        "spam_sites": len(sites),
        "exported_spam_pages": exported,
        "signals_in_spam_pages": dict(reasons),
        "read_only": True,
    }
    text = json.dumps(summary, ensure_ascii=False, indent=2)
    (out / "spam-summary.json").write_text(text, encoding="utf-8")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
