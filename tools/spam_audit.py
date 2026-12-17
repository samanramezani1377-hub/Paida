#!/usr/bin/env python3
"""Read-only diagnostic report for stored spam and site-quality scores.

No labels are inferred as truth. The CSVs are stratified review candidates so a
human can measure false positives and false negatives after adding labels.
"""
from __future__ import annotations

import argparse
import csv
import io
import json
import sqlite3
from collections import Counter
from pathlib import Path


SIGNALS_VERSION = 1
SCORE_VERSION = 3
SIGNALS = ("host", "title", "betting", "invite", "drugs", "stuffing", "links", "news")
PAGE_FIELDS = (
    "host", "url", "title", "description", "text_preview", "spam", "quality",
    "signals", "review_reason", "human_label", "review_notes",
)


def decode_signals(raw: bytes | None) -> dict[str, int]:
    if not raw:
        return {}
    return {name: value for name, value in zip(SIGNALS, raw) if value}


def preview(raw: bytes | None) -> str:
    if not raw:
        return ""
    try:
        import zstandard

        with zstandard.ZstdDecompressor().stream_reader(io.BytesIO(raw)) as reader:
            return reader.read(2500).decode("utf-8", "replace")
    except zstandard.ZstdError:
        return "[text decompression failed]"


def write_csv(path: Path, fields: tuple[str, ...], rows: list[dict]) -> None:
    with path.open("w", newline="", encoding="utf-8-sig") as f:
        writer = csv.DictWriter(f, fieldnames=fields)
        writer.writeheader()
        writer.writerows(rows)


def page_record(row: sqlite3.Row, reason: str) -> dict:
    return {
        "host": row["host"],
        "url": row["url"],
        "title": row["title"],
        "description": row["description"],
        "text_preview": preview(row["text_z"]),
        "spam": row["spam"],
        "quality": row["quality"],
        "signals": json.dumps(decode_signals(row["signals"]), ensure_ascii=False),
        "review_reason": reason,
        "human_label": "",
        "review_notes": "",
    }


def simhash_metrics(conn: sqlite3.Connection) -> tuple[int, int, int]:
    """Return (pages with SimHash, duplicate page instances, affected sites).

    The aggregation is per host so duplicate hashes are counted within a
    site. The outer query must sum each host's page count; COUNT(*) there
    would count host groups rather than pages.
    """
    row = conn.execute(
        """SELECT COALESCE(SUM(n), 0),
                  COALESCE(SUM(n - distinct_hashes), 0),
                  COALESCE(SUM(CASE WHEN n > distinct_hashes THEN 1 ELSE 0 END), 0)
           FROM (
             SELECT host, COUNT(*) AS n, COUNT(DISTINCT simhash) AS distinct_hashes
             FROM urls
             WHERE text_z IS NOT NULL AND simhash IS NOT NULL
             GROUP BY host
           )"""
    ).fetchone()
    return tuple(int(value or 0) for value in row)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", default="data/paida.db")
    parser.add_argument("--out", default="spam-audit")
    parser.add_argument("--per-band", type=int, default=25)
    args = parser.parse_args()
    db = Path(args.db).resolve()
    if not db.is_file():
        raise SystemExit(f"Database not found: {db}")
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)

    conn = sqlite3.connect(f"file:{db.as_posix()}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA query_only=ON")
    tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
    if "site_ratings" not in tables:
        raise SystemExit("site_ratings table is missing; run Spam Scan first")

    total, stored, scored, pending = conn.execute(
        """SELECT COUNT(*), COUNT(text_z),
                  SUM(CASE WHEN text_z IS NOT NULL AND spam IS NOT NULL THEN 1 ELSE 0 END),
                  SUM(CASE WHEN text_z IS NOT NULL AND
                       (spam IS NULL OR COALESCE(sig_v,0) < ? OR COALESCE(score_v,0) < ?)
                       THEN 1 ELSE 0 END)
           FROM urls""",
        (SIGNALS_VERSION, SCORE_VERSION),
    ).fetchone()
    trusted = {r[0].removeprefix("www.") for r in conn.execute("SELECT host FROM trusted_hosts")}
    bands = [
        (0, 19, "0-19"), (20, 49, "20-49"), (50, 69, "50-69"),
        (70, 89, "70-89"), (90, 100, "90-100"),
    ]
    score_bands = {}
    for low, high, label in bands:
        score_bands[label] = conn.execute(
            "SELECT COUNT(*) FROM urls WHERE text_z IS NOT NULL AND spam BETWEEN ? AND ?",
            (low, high),
        ).fetchone()[0]

    signal_counts: Counter[str] = Counter()
    for (raw,) in conn.execute(
        "SELECT signals FROM urls WHERE text_z IS NOT NULL AND spam IS NOT NULL"
    ):
        signal_counts.update(decode_signals(raw).keys())

    candidates: list[dict] = []
    base_sql = """SELECT host, url, COALESCE(title,'') AS title,
                         COALESCE(description,'') AS description,
                         spam, COALESCE(quality,50) AS quality, signals, text_z
                  FROM urls WHERE text_z IS NOT NULL AND spam IS NOT NULL"""
    for low, high, label in bands:
        rows = conn.execute(
            base_sql + " AND spam BETWEEN ? AND ? ORDER BY url LIMIT ?",
            (low, high, max(1, args.per_band)),
        )
        candidates.extend(page_record(row, f"score band {label}") for row in rows)

    fp_rows = conn.execute(
        base_sql + """ AND spam >= 70 AND
          (COALESCE(quality,50) >= 70 OR substr(signals,8,1) > x'00'
           OR host IN (SELECT host FROM trusted_hosts))
          ORDER BY url LIMIT 50""",
    )
    candidates.extend(
        page_record(row, "possible false positive: trusted host, high quality or news signal")
        for row in fp_rows
    )

    fn_rows = conn.execute(
        base_sql + """ AND spam < 70 AND signals IS NOT NULL
          AND (substr(signals,1,1) >= x'80' OR substr(signals,2,1) >= x'80'
               OR substr(signals,3,1) >= x'80' OR substr(signals,4,1) >= x'80'
               OR substr(signals,5,1) >= x'80' OR substr(signals,7,1) >= x'c0')
          ORDER BY url LIMIT 50""",
    )
    candidates.extend(
        page_record(row, "possible false negative: strong individual spam signal")
        for row in fn_rows
    )

    unique = {}
    for row in candidates:
        unique.setdefault(row["url"], row)
    write_csv(out / "page-review.csv", PAGE_FIELDS, list(unique.values()))

    site_total = conn.execute("SELECT COUNT(*) FROM site_ratings").fetchone()[0]
    simhash_pages, exact_hash_duplicates, sites_with_exact_duplicates = simhash_metrics(conn)
    rated_trusted = conn.execute(
        "SELECT COUNT(*) FROM site_ratings WHERE host IN (SELECT host FROM trusted_hosts)"
    ).fetchone()[0]
    site_spam_bands = {}
    site_quality_bands = {}
    for low, high, label in [
        (0, 24, "0-24"), (25, 49, "25-49"), (50, 69, "50-69"),
        (70, 89, "70-89"), (90, 100, "90-100"),
    ]:
        site_spam_bands[label] = conn.execute(
            "SELECT COUNT(*) FROM site_ratings WHERE spam BETWEEN ? AND ?",
            (low, high),
        ).fetchone()[0]
        site_quality_bands[label] = conn.execute(
            "SELECT COUNT(*) FROM site_ratings WHERE quality BETWEEN ? AND ?",
            (low, high),
        ).fetchone()[0]
    site_rows = conn.execute(
        """SELECT s.host, s.spam, s.quality, s.pages, s.trust, s.distrust, s.copied,
                  COALESCE(h.simhash_pages,0) AS simhash_pages,
                  COALESCE(h.exact_hash_duplicates,0) AS exact_hash_duplicates
           FROM site_ratings s
           LEFT JOIN (
             SELECT host, COUNT(*) AS simhash_pages,
                    COUNT(*) - COUNT(DISTINCT simhash) AS exact_hash_duplicates
             FROM urls WHERE text_z IS NOT NULL AND simhash IS NOT NULL GROUP BY host
           ) h ON h.host = s.host
           ORDER BY CASE WHEN s.spam >= 25 THEN 0 ELSE 1 END,
                    s.quality ASC, s.spam DESC, s.host
           LIMIT 250"""
    )
    site_fields = (
        "host", "spam", "quality", "pages", "trust", "distrust", "copied",
        "simhash_pages", "exact_hash_duplicates",
        "trusted", "review_reason", "human_label", "review_notes",
    )
    sites = []
    for row in site_rows:
        sites.append({
            **dict(row), "trusted": row["host"] in trusted,
            "review_reason": (
                "trusted site with nonzero spam" if row["host"] in trusted and row["spam"] >= 25
                else "high spam and high quality" if row["spam"] >= 25 and row["quality"] >= 70
                else "high spam" if row["spam"] >= 25
                else "low quality" if row["quality"] < 25
                else "exact SimHash duplicates" if row["exact_hash_duplicates"] > 0
                else ""
            ),
            "human_label": "", "review_notes": "",
        })
    write_csv(out / "site-review.csv", site_fields, sites)

    summary = {
        "known_urls": total or 0,
        "stored_pages": stored or 0,
        "scored_pages": scored or 0,
        "pending_pages": pending or 0,
        "trusted_sites": len(trusted),
        "rated_sites_total": site_total,
        "rated_trusted_sites": rated_trusted,
        "simhash_pages": simhash_pages or 0,
        "exact_hash_duplicate_pages": exact_hash_duplicates or 0,
        "sites_with_exact_hash_duplicates": sites_with_exact_duplicates or 0,
        "site_spam_bands": site_spam_bands,
        "site_quality_bands": site_quality_bands,
        "site_review_rows": len(sites),
        "signals_version": SIGNALS_VERSION,
        "score_version": SCORE_VERSION,
        "page_score_bands": score_bands,
        "pages_with_signal": dict(signal_counts),
        "candidate_pages_for_manual_review": len(unique),
        "ground_truth_labels_available": False,
        "false_positive_rate": None,
        "false_negative_rate": None,
        "note": "Candidate groups are heuristics, not confirmed errors. Fill human_label with spam/clean before calculating FP/FN.",
    }
    (out / "summary.json").write_text(
        json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    lines = [
        "# Paida spam and quality audit",
        "",
        f"- Known URLs: {total or 0:,}",
        f"- Stored pages: {stored or 0:,}",
        f"- Scored pages: {scored or 0:,}",
        f"- Pending pages: {pending or 0:,}",
        f"- Trusted sites: {len(trusted):,}",
        f"- Rated sites: {site_total:,}",
        f"- Pages with SimHash: {simhash_pages or 0:,}",
        f"- Exact SimHash duplicate page instances: {exact_hash_duplicates or 0:,}",
        f"- Sites with exact SimHash duplicates: {sites_with_exact_duplicates or 0:,}",
        "",
        "## Page score distribution",
        "",
        "| Score | Pages |",
        "|---|---:|",
    ]
    lines.extend(f"| {band} | {count:,} |" for band, count in score_bands.items())
    lines.extend([
        "", "## Site spam distribution", "",
        "| Site spam score | Sites |", "|---|---:|",
    ])
    lines.extend(f"| {band} | {count:,} |" for band, count in site_spam_bands.items())
    lines.extend([
        "", "## Site quality distribution", "",
        "| Site quality score | Sites |", "|---|---:|",
    ])
    lines.extend(f"| {band} | {count:,} |" for band, count in site_quality_bands.items())
    lines.extend([
        "", "## Stored signal prevalence", "",
        "| Signal | Pages with signal |", "|---|---:|",
    ])
    lines.extend(f"| {name} | {signal_counts[name]:,} |" for name in SIGNALS)
    lines.extend([
        "", "## Interpretation", "",
        "This database contains no independent human labels, so false-positive and false-negative rates cannot honestly be calculated yet.",
        "The page-review CSV includes score bands plus heuristic candidates for possible false positives and false negatives. The site-review CSV highlights sites worth checking.",
        "Fill human_label with spam or clean and review_notes after manual inspection; only then can precision, recall, and error rates be measured.",
        "",
        "The audit opened SQLite in read-only mode and did not modify the crawler database.",
    ])
    (out / "report.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(json.dumps(summary, ensure_ascii=False))
    conn.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
