"""Report on search quality and data coverage, for the Search workflow.

Reads the data directory and queries/sample.tsv, runs every query through the
paida binary, and writes report.md and results.json to the report directory.
Lines like "# category: news" in the TSV group the queries that follow.
"""

import json
import os
import sqlite3
import subprocess
import time
from collections import Counter, defaultdict
from pathlib import Path

BIN = "./target/release/paida"
OUT = Path("report")
PREVIOUS = Path("previous/results.json")


def search(query):
    start = time.time()
    done = subprocess.run([BIN, "search", query], capture_output=True, text=True, check=True)
    return json.loads(done.stdout), (time.time() - start) * 1000


def add_excerpts(db, results):
    """The start of each returned page, for the judge. Not put in report.md."""
    done = {}
    for r in results:
        # The judge evaluates only the top five hits; avoid decompressing 6-10.
        for h in r["hits"][:5]:
            url = h["url"]
            if url not in done:
                row = db.execute("SELECT text_z FROM urls WHERE url = ?", (url,)).fetchone()
                text = ""
                if row and row[0]:
                    text = subprocess.run(["zstd", "-dcq"], input=row[0], capture_output=True,
                                          check=True).stdout.decode("utf-8", "replace")
                done[url] = text[:700]
            h["excerpt"] = done[url]


def judged_queries():
    category = "other"
    for line in Path("queries/sample.tsv").read_text(encoding="utf-8").splitlines():
        if line.startswith("# category:"):
            category = line.split(":", 1)[1].strip()
        elif not line.startswith("#") and "\t" in line:
            query, accepted = line.split("\t", 1)
            yield category, query, [a.strip() for a in accepted.split("|") if a.strip()]


def query_set_integrity():
    rows = list(judged_queries())
    queries = [query for _, query, _ in rows]
    duplicates = sorted(q for q, count in Counter(queries).items() if count > 1)
    malformed = [
        number for number, line in enumerate(
            Path("queries/sample.tsv").read_text(encoding="utf-8").splitlines(), 1
        )
        if line.strip() and not line.startswith("#") and "\\t" not in line
    ]
    counts = Counter(category for category, _, _ in rows)
    return [
        f"evaluation queries {len(rows)}, unique {len(set(queries))}, "
        f"duplicate query texts {len(duplicates)}, malformed rows {len(malformed)}",
        "category counts: " + ", ".join(f"{name} {count}" for name, count in sorted(counts.items())),
        "duplicate queries: " + ("; ".join(duplicates) if duplicates else "none"),
        "malformed line numbers: " + (", ".join(map(str, malformed)) if malformed else "none"),
    ]


def run_queries():
    results = []
    for category, query, accepted in judged_queries():
        hits, ms = search(query)
        rank = next(
            (i for i, h in enumerate(hits, 1) if any(a in h["url"] for a in accepted)), None
        )
        results.append(
            {"category": category, "query": query, "accepted": accepted,
             "rank": rank, "ms": round(ms), "hits": hits}
        )
    return results


def score(rows):
    found = sum(1 for r in rows if r["rank"])
    mrr = sum(1 / r["rank"] for r in rows if r["rank"]) / max(len(rows), 1)
    return f"hit@10 {found}/{len(rows)}, MRR {mrr:.3f}"


def hit_line(i, h):
    return f"  {i}. {h['title'][:70]} | {h['url'][:110]}"


def overview(db, results):
    known, pages, dirty = db.execute(
        "SELECT COUNT(*), COUNT(text_z), SUM(dirty) FROM urls"
    ).fetchone()
    times = sorted(r["ms"] for r in results)
    at = lambda q: times[min(len(times) - 1, int(len(times) * q))] if times else 0
    top = db.execute(
        "SELECT host, COUNT(*) n FROM urls WHERE text_z IS NOT NULL "
        "GROUP BY host ORDER BY n DESC LIMIT 15"
    ).fetchall()
    first = Counter(r["hits"][0]["host"] for r in results if r["hits"])
    short = sum(1 for r in results if len(r["hits"]) < 10)
    return [
        score(results),
        f"known URLs {known}, stored pages {pages}, waiting for the index {dirty or 0}",
        f"query time with process start: p50 {at(0.5)} ms, p95 {at(0.95)} ms",
        f"queries with fewer than 10 results: {short}",
        "most stored pages: " + ", ".join(f"{h} {n}" for h, n in top),
        "most often first result: " + ", ".join(f"{h} {n}" for h, n in first.most_common(10)),
    ]


def categories(results):
    groups = defaultdict(list)
    for r in results:
        groups[r["category"]].append(r)
    return [f"{name}: {score(rows)}" for name, rows in groups.items()]


def changes(results):
    if not PREVIOUS.exists():
        return ["no earlier report to compare with"]
    old = {r["query"]: r for r in json.loads(PREVIOUS.read_text(encoding="utf-8"))}
    both = [r for r in results if r["query"] in old]
    lines = [f"now: {score(both)}", f"before: {score([old[r['query']] for r in both])}"]
    worse, better = [], []
    for r in both:
        was, now = old[r["query"]]["rank"], r["rank"]
        if was == now:
            continue
        row = f"{r['query']}: {was or '-'} -> {now or '-'}"
        (worse if (now or 99) > (was or 99) else better).append(row)
    return lines + ["worse: " + ("; ".join(worse) or "none"),
                    "better: " + ("; ".join(better) or "none")]


def missing_sites(db, results):
    wanted = sorted({a for r in results for a in r["accepted"]})
    lines = []
    for site in wanted:
        where = "FROM urls WHERE host = ? OR host = ? OR host LIKE ?"
        args = (site, "www." + site, "%." + site)
        known, fetched, pages = db.execute(
            f"SELECT COUNT(*), COUNT(fetched_at), COUNT(text_z) {where}", args
        ).fetchone()
        if pages:
            continue
        seeded = db.execute(
            "SELECT MAX(seed) FROM hosts WHERE host IN (?, ?)", args[:2]
        ).fetchone()[0]
        errors = db.execute(
            f"SELECT substr(error, 1, 60), COUNT(*) FROM urls WHERE (host = ? OR host = ? "
            "OR host LIKE ?) AND error IS NOT NULL GROUP BY 1 ORDER BY 2 DESC LIMIT 3",
            args,
        ).fetchall()
        why = "; ".join(f"{e} x{n}" for e, n in errors) or (
            "never fetched" if known else "no URL known"
        )
        lines.append(f"{site}: seed={'yes' if seeded else 'no'} known={known} "
                     f"fetched={fetched} | {why}")
    return lines or ["none"]


def misses(results):
    blocks = []
    for r in results:
        if r["rank"]:
            continue
        lines = [f"{r['query']} (wanted: {', '.join(r['accepted'][:4])})"]
        lines += [hit_line(i, h) for i, h in enumerate(r["hits"][:3], 1)] or ["  no results"]
        blocks.append("\n".join(lines))
    return blocks or ["none"]


def watched():
    path = Path("queries/three-words.txt")
    queries = [q.strip() for q in path.read_text(encoding="utf-8").splitlines() if q.strip()]
    if os.environ.get("QUERY", "").strip():
        queries.insert(0, os.environ["QUERY"].strip())
    blocks = []
    for q in queries:
        hits, ms = search(q)
        lines = [f"{q} ({len(hits)} results, {ms:.0f} ms)"]
        lines += [hit_line(i, h) for i, h in enumerate(hits, 1)]
        blocks.append("\n".join(lines))
    return blocks


def chunks(blocks, size=3500):
    text = ""
    for block in blocks:
        if text and len(text) + len(block) > size:
            yield text
            text = ""
        text += block + "\n"
    if text:
        yield text


def notice(title, text):
    escaped = text.replace("%", "%25").replace("\r", "").replace("\n", "%0A")
    print(f"::notice title={title}::{escaped}")


def main():
    OUT.mkdir(exist_ok=True)
    db = sqlite3.connect("data/paida.db")
    results = run_queries()
    add_excerpts(db, results)
    sections = {
        "Overview": overview(db, results),
        "Evaluation query set": query_set_integrity(),
        "Categories": categories(results),
        "Changes since the last report": changes(results),
        "Accepted sites with no page": missing_sites(db, results),
        "Missed queries, first 3 results": misses(results),
        "Watched queries": watched(),
    }
    report = "".join(
        f"## {title}\n\n```\n" + "\n".join(lines) + "\n```\n\n"
        for title, lines in sections.items()
    )
    (OUT / "report.md").write_text(report, encoding="utf-8")
    (OUT / "results.json").write_text(json.dumps(results, ensure_ascii=False), encoding="utf-8")
    print(report)
    # GitHub keeps 10 notices per step; the rest is in the summary and artifact.
    notes = []
    for title, lines in sections.items():
        if title != "Watched queries":
            notes += [(title, part) for part in chunks(lines)]
    for title, text in notes[:10]:
        notice(title, text)


if __name__ == "__main__":
    main()
