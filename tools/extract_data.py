#!/usr/bin/env python3
"""Read-only extraction of Spam Scan audit data from data/paida.db.

The database is opened with SQLite mode=ro and query_only enabled. This script
never updates, creates, vacuums, or otherwise writes to the source database.
"""
from __future__ import annotations

import argparse
import csv
import json
import re
import sqlite3
import sys
import unicodedata
from collections import Counter
from pathlib import Path
from urllib.parse import quote

try:
    import zstandard
except ImportError as exc:
    raise SystemExit("Missing dependency: install zstandard") from exc

THRESHOLD = 70
SITE_MIN_BAD = 5
SITE_BAD_PERCENT = 30
TITLE_PHRASES = [
    "خرید بک لینک", "خرید بکلینک", "خرید رپورتاژ",
    "برای کلمه کلیدی", "سایت شرط بندی",
    "سایت پیش بینی فوتبال با ضریب",
]
HOST_MARKS = [
    "backlink", "1xbet", "xborobet", "shartbandi", "onlinecasino",
    "viagra", "cialis", "levitra", "baclofen", "cymbalta", "tramadol",
    "canadianpharm", "withoutdoctor", "withoutprescription",
]
BETTING_PHRASES = [
    "سایت شرط بندی", "کازینو آنلاین", "بازی انفجار",
    "سایت پیش بینی", "سایت بت", "شرط بندی فوتبال",
]
BAIT_PHRASES = ["بونوس", "ضریب", "شارژ حساب", "ثبت نام در سایت", "برداشت جایزه"]
DRUG_PHRASES = [
    "viagra", "cialis", "levitra", "without prescription",
    "without a doctor", "canadian pharmacy",
]
COMMON_WORDS = {"است", "این", "برای", "تومان", "قیمت", "شود", "های", "خرید"}
PREFIXES = {"می", "نمی"}
SUFFIXES = {"ها", "های", "هایی", "تر", "ترین"}
NOMINAL_SUFFIXES = ["هایی", "های", "ترین", "ها", "تر", "ان", "ات", "ی"]
VERB_SUFFIXES = ["اند", "ند", "یم", "ید", "ام", "ای", "م", "ی", "د"]
VERB_ROOTS = {
    "رفت", "کرد", "گفت", "شد", "آمد", "دید", "داشت", "بود", "برد",
    "خوان", "نوشت", "گذاشت", "خواست", "توان", "دان", "دار", "گیر",
    "کن", "گو", "رو", "آور", "ساز",
}
STEM_EXCEPTIONS = {
    "ایران", "ایرانی", "تنها", "رها", "خیلی", "یعنی", "برای", "روی",
    "یکی", "حتی", "ولی", "موسیقی", "فارسی", "عربی", "انگلیسی",
    "روسی", "ترکی", "فرانسوی", "آلمانی", "ایتالیایی",
}
ZWNJ = "\u200c"


def normalize_words(value: str) -> list[str]:
    mapped = []
    for char in value:
        if char in "يى":
            char = "ی"
        elif char == "ك":
            char = "ک"
        elif char in "ةۀ":
            char = "ه"
        elif char in "أإٱآ":
            char = "ا"
        elif char == "ؤ":
            char = "و"
        elif "۰" <= char <= "۹":
            char = chr(ord("0") + ord(char) - ord("۰"))
        elif "٠" <= char <= "٩":
            char = chr(ord("0") + ord(char) - ord("٠"))
        elif "\u064b" <= char <= "\u065f" or char in {"\u0670", "ـ", "\u200e", "\u200f", "\u00ad"}:
            continue
        if char == ZWNJ or char.isalnum():
            mapped.append(char.lower())
        else:
            mapped.append(" ")
    raw_words = "".join(mapped).split()
    out: list[str] = []
    glue_next = False
    for raw in raw_words:
        word = raw.strip(ZWNJ)
        if not word:
            continue
        if out and (glue_next or word in SUFFIXES):
            out[-1] += ZWNJ + word
        else:
            out.append(word)
        glue_next = word in PREFIXES
    return out


def stem(word: str) -> str:
    if word in STEM_EXCEPTIONS:
        return word
    prefixed = word.startswith("می") or word.startswith("نمی")
    if prefixed:
        for suffix in VERB_SUFFIXES:
            if word.endswith(suffix):
                root = word[:-len(suffix)].rstrip(ZWNJ)
                base = root.removeprefix("نمی").removeprefix("می")
                if base in VERB_ROOTS:
                    return root
    else:
        for suffix in VERB_SUFFIXES:
            if word.endswith(suffix) and word[:-len(suffix)] in VERB_ROOTS:
                return word[:-len(suffix)]
    for suffix in NOMINAL_SUFFIXES:
        if word.endswith(suffix):
            rest = word[:-len(suffix)].rstrip(ZWNJ)
            if len(rest) >= 3:
                return rest
    return word


def query_words(value: str) -> list[str]:
    return [stem(word.replace(ZWNJ, "")) for word in normalize_words(value)]


def padded_phrases(phrases: list[str]) -> list[str]:
    return [" " + " ".join(query_words(p)) + " " for p in phrases]


def phrase_hits(joined: str, phrases: list[str]) -> int:
    return sum(joined.count(p) for p in padded_phrases(phrases))


def host_is_spam(host: str) -> bool:
    host = host.lower().replace("specialis", "").replace("socialis", "")
    return any(mark in host for mark in HOST_MARKS)


def explain_score(host: str, title: str, body: str, stored_score: int) -> tuple[str, int]:
    if host_is_spam(host):
        return "host_match", 100
    title_joined = " " + " ".join(query_words(title)) + " "
    if any(p in title_joined for p in padded_phrases(TITLE_PHRASES)):
        return "title_phrase", 100

    words = query_words(title + " " + body)
    if not words:
        return "no_text_or_unclassified", 0
    joined = " " + " ".join(words) + " "
    dense = lambda n, per_thousand: n * 1000 >= len(words) * per_thousand

    betting = phrase_hits(joined, BETTING_PHRASES)
    if betting >= 5 and dense(betting, 5) and phrase_hits(joined, BAIT_PHRASES) >= 2:
        return "gambling_content", 100

    drugs = phrase_hits(joined, DRUG_PHRASES)
    has_persian = any("\u0600" <= char <= "\u06ff" for char in body)
    if has_persian and drugs >= 3 and dense(drugs, 3):
        return "drug_content", 90

    if len(words) >= 300:
        counts = Counter(w for w in words if len(w) >= 3 and w not in COMMON_WORDS)
        top = max(counts.values(), default=0)
        if top * 8 >= len(words):
            return "keyword_stuffing", 70

    if stored_score >= THRESHOLD:
        return "stored_score_recompute_mismatch", 0
    return "below_threshold", 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", default="data/paida.db")
    parser.add_argument("--out", default="extraction-report")
    args = parser.parse_args()
    db_path = Path(args.db).resolve()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    if not db_path.is_file():
        raise SystemExit(f"Database not found: {db_path}")

    # URI mode=ro prevents writes at the SQLite connection layer.
    uri = "file:" + quote(str(db_path), safe="/") + "?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA query_only=ON")

    tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
    required = {"urls", "site_spam", "trusted_hosts"}
    missing = required - tables
    if missing:
        raise SystemExit("Database schema is missing required tables: " + ", ".join(sorted(missing)))

    integrity = conn.execute("PRAGMA quick_check").fetchone()[0]
    if integrity != "ok":
        raise SystemExit(f"SQLite quick_check failed: {integrity}")

    totals = conn.execute("""
        SELECT COUNT(*) AS known,
               SUM(CASE WHEN text_z IS NOT NULL THEN 1 ELSE 0 END) AS stored_pages,
               SUM(CASE WHEN text_z IS NOT NULL AND spam IS NOT NULL THEN 1 ELSE 0 END) AS scored_pages,
               SUM(CASE WHEN text_z IS NOT NULL AND spam IS NULL THEN 1 ELSE 0 END) AS unscored_pages,
               SUM(CASE WHEN text_z IS NOT NULL AND spam >= ? THEN 1 ELSE 0 END) AS spam_pages
        FROM urls
    """, (THRESHOLD,)).fetchone()

    trusted = {r[0] for r in conn.execute("SELECT host FROM trusted_hosts")}
    site_rows = conn.execute("""
        SELECT host, checked, bad
        FROM site_spam
        ORDER BY CASE WHEN checked > 0 THEN (bad * 1.0 / checked) ELSE 0 END DESC,
                 bad DESC, host ASC
    """).fetchall()

    flagged_sites = []
    for row in site_rows:
        is_spam_site = row["bad"] >= SITE_MIN_BAD and row["bad"] * 100 >= row["checked"] * SITE_BAD_PERCENT
        if is_spam_site and row["host"] not in trusted:
            flagged_sites.append({
                "host": row["host"], "checked_pages": row["checked"],
                "spam_pages": row["bad"],
                "spam_percent": round(row["bad"] * 100.0 / row["checked"], 2) if row["checked"] else 0.0,
                "trusted": False,
            })

    with (out / "spam-sites.csv").open("w", newline="", encoding="utf-8-sig") as f:
        writer = csv.DictWriter(f, fieldnames=["host", "checked_pages", "spam_pages", "spam_percent", "trusted"])
        writer.writeheader()
        writer.writerows(flagged_sites)

    decoder = zstandard.ZstdDecompressor()
    reason_counts: Counter[str] = Counter()
    exported_pages = 0
    mismatch_examples = []
    with (out / "spam-pages.jsonl").open("w", encoding="utf-8") as f:
        cursor = conn.execute("""
            SELECT url, host, COALESCE(title, '') AS title, spam, text_z
            FROM urls WHERE text_z IS NOT NULL AND spam >= ?
            ORDER BY host, url
        """, (THRESHOLD,))
        for row in cursor:
            try:
                import io
                with decoder.stream_reader(io.BytesIO(row["text_z"])) as reader:
                    body = reader.read().decode("utf-8", errors="replace")
            except Exception:
                body = ""
            reason, recomputed = explain_score(row["host"], row["title"], body, row["spam"])
            reason_counts[reason] += 1
            if reason == "stored_score_recompute_mismatch" and len(mismatch_examples) < 20:
                mismatch_examples.append({"url": row["url"], "host": row["host"], "stored_score": row["spam"]})
            excerpt = re.sub(r"\s+", " ", body).strip()[:500]
            record = {
                "host": row["host"], "url": row["url"], "title": row["title"],
                "stored_spam_score": row["spam"], "recomputed_score": recomputed,
                "reason": reason, "text_excerpt": excerpt,
            }
            f.write(json.dumps(record, ensure_ascii=False) + "\n")
            exported_pages += 1

    summary = {
        "database": str(db_path),
        "sqlite_quick_check": integrity,
        "known_urls": totals["known"],
        "stored_pages": totals["stored_pages"] or 0,
        "scored_pages": totals["scored_pages"] or 0,
        "unscored_stored_pages": totals["unscored_pages"] or 0,
        "spam_pages_stored": totals["spam_pages"] or 0,
        "site_spam_rows": len(site_rows),
        "trusted_hosts": len(trusted),
        "spam_sites_after_minimum_and_percentage_and_trust_rules": len(flagged_sites),
        "exported_spam_pages": exported_pages,
        "reason_counts_recomputed": dict(reason_counts),
        "recompute_mismatch_examples": mismatch_examples,
        "read_only": True,
    }
    (out / "spam-summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")

    print("=== PAIDA READ-ONLY EXTRACTION SUMMARY ===")
    print(f"SQLite quick_check: {integrity}")
    print(f"Known URLs: {summary['known_urls']:,}")
    print(f"Stored pages: {summary['stored_pages']:,}")
    print(f"Scored stored pages: {summary['scored_pages']:,}")
    print(f"Unscored stored pages: {summary['unscored_stored_pages']:,}")
    print(f"Pages with stored spam score >= {THRESHOLD}: {summary['spam_pages_stored']:,}")
    print(f"Site rows: {len(site_rows):,}; trusted hosts: {len(trusted):,}")
    print(f"Sites meeting spam rules (excluding trusted): {len(flagged_sites):,}")
    print(f"Spam pages exported: {exported_pages:,}")
    print("Recomputed reason counts:")
    for reason, count in reason_counts.most_common():
        print(f"  {reason}: {count:,}")
    print("Top flagged sites (host | bad/checked | percent):")
    for item in sorted(flagged_sites, key=lambda x: (-x["spam_percent"], -x["spam_pages"], x["host"]))[:20]:
        print(f"  {item['host']} | {item['spam_pages']}/{item['checked_pages']} | {item['spam_percent']:.2f}%")
    if mismatch_examples:
        print(f"WARNING: {len(mismatch_examples)} sample stored-score/recompute mismatches; inspect spam-pages.jsonl.")
        for item in mismatch_examples[:5]:
            print(f"  mismatch: {item['host']} | {item['url']} | stored={item['stored_score']}")
    print("Read-only verification: PRAGMA query_only=ON; SQLite URI mode=ro; no source DB writes.")
    print("Output files: spam-sites.csv, spam-pages.jsonl, spam-summary.json")
    conn.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
