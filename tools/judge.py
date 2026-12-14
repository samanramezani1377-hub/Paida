"""Judge search results by their content, without a list of expected sites.

A multilingual reranking model reads each query with the title and start of
each returned page, and scores how well the page answers it (0 to 1). The
scores are a model's opinion: check them by eye before trusting a change that
rests on them. Reads report/results.json, writes judged/.
"""

import hashlib
import json
import re
from collections import defaultdict
from pathlib import Path

MODEL = "BAAI/bge-reranker-v2-m3"
RELEVANT = 0.5
# A fixed sample keeps a run short and lets runs be compared.
SAMPLE = 100
TOP = 5
OUT = Path("judged")
# Queries whose answers go stale, and years that are no longer current.
TIMELY = ("امروز", "فردا", "امشب", "این ماه", "اخبار", "قیمت", "نتایج", "امسال")
OLD_YEAR = re.compile(r"(13[5-9]\d|140[0-4]|20[01]\d|202[0-4])")
DIGITS = str.maketrans("۰۱۲۳۴۵۶۷۸۹٠١٢٣٤٥٦٧٨٩", "01234567890123456789")


def passages(hit):
    """The title alone, and with the start of the text. The better score wins,
    so menus at the top of a page cannot hide a title that answers."""
    return hit["title"], f"{hit['title']}\n{hit.get('excerpt', '')}"


def key(query, text):
    joined = "\0".join((MODEL, query, text))
    return hashlib.sha1(joined.encode("utf-8")).hexdigest()


def sample(results):
    """The same queries every time: ordered by a hash of their text."""
    chosen = sorted(results, key=lambda r: hashlib.sha1(r["query"].encode()).digest())[:SAMPLE]
    for r in chosen:
        r["hits"] = r["hits"][:TOP]
    return chosen


def score_all(results):
    old = Path("previous/scores.json")
    cache = json.loads(old.read_text()) if old.exists() else {}
    wanted = {
        key(r["query"], text): (r["query"], text)
        for r in results
        for h in r["hits"]
        for text in passages(h)
    }
    todo = [k for k in wanted if k not in cache]
    print(f"{len(wanted)} pairs, {len(todo)} not judged before", flush=True)
    if todo:
        from sentence_transformers import CrossEncoder

        model = CrossEncoder(MODEL, max_length=256)
        for start in range(0, len(todo), 320):
            batch = todo[start : start + 320]
            scores = model.predict([wanted[k] for k in batch], batch_size=16)
            cache.update({k: round(float(s), 4) for k, s in zip(batch, scores)})
            print(f"judged {start + len(batch)}/{len(todo)}", flush=True)
    return {k: cache[k] for k in wanted}


def measure(rows):
    n = max(len(rows), 1)
    any_relevant = sum(1 for r in rows if r["first"])
    mrr = sum(1 / r["first"] for r in rows if r["first"]) / n
    p5 = sum(sum(s >= RELEVANT for s in r["scores"][:5]) / 5 for r in rows) / n
    top1 = sum(1 for r in rows if r["scores"] and r["scores"][0] >= RELEVANT)
    return (f"relevant in top {TOP} {any_relevant}/{len(rows)}, first result relevant "
            f"{top1}/{len(rows)}, share of top 5 relevant {p5:.2f}, MRR {mrr:.3f}")


def stale(rows):
    timely = [r for r in rows if any(w in r["query"] for w in TIMELY)]
    old = [
        r for r in timely
        if r["hits"] and OLD_YEAR.search(r["hits"][0]["title"].translate(DIGITS))
    ]
    return f"timely queries with an old year in the first title: {len(old)}/{len(timely)}"


def block(r):
    lines = [r["query"]]
    lines += [
        f"  {s:.2f} {h['title'][:70]} | {h['url'][:110]}"
        for h, s in zip(r["hits"], r["scores"])
    ] or ["  no results"]
    return "\n".join(lines)


def main():
    OUT.mkdir(exist_ok=True)
    results = json.loads(Path("report/results.json").read_text(encoding="utf-8"))
    results = sample(results)
    scores = score_all(results)
    for r in results:
        r["scores"] = [max(scores[key(r["query"], t)] for t in passages(h)) for h in r["hits"]]
        r["first"] = next((i for i, s in enumerate(r["scores"], 1) if s >= RELEVANT), None)
    groups = defaultdict(list)
    for r in results:
        groups[r["category"]].append(r)
    summary = [measure(results), stale(results)]
    summary += [f"{name}: {measure(rows)}" for name, rows in groups.items()]

    old = Path("previous/judged.json")
    if old.exists():
        before = json.loads(old.read_text(encoding="utf-8"))
        both = [r for r in results if r["query"] in before]
        was = [before[r["query"]] for r in both]
        for r in was:
            r["scores"] = r["scores"][:TOP]
            r["first"] = next((i for i, s in enumerate(r["scores"], 1) if s >= RELEVANT), None)
        lost = [r["query"] for r in both if before[r["query"]]["first"] and not r["first"]]
        gained = [r["query"] for r in both if r["first"] and not before[r["query"]]["first"]]
        summary += [f"same queries now: {measure(both)}", f"before: {measure(was)}",
                    "lost: " + ("; ".join(lost) or "none"),
                    "gained: " + ("; ".join(gained) or "none")]

    weak = [r for r in results if not r["first"]]
    report = "## Summary\n\n```\n" + "\n".join(summary) + "\n```\n\n"
    report += f"## No relevant result ({len(weak)})\n\n```\n"
    report += "\n".join(block(r) for r in weak) + "\n```\n\n"
    report += "## Every other query\n\n```\n"
    report += "\n".join(block(r) for r in results if r["first"]) + "\n```\n"
    (OUT / "judged.md").write_text(report, encoding="utf-8")
    (OUT / "summary.md").write_text("\n".join(summary) + "\n", encoding="utf-8")
    (OUT / "scores.json").write_text(json.dumps(scores))
    (OUT / "judged.json").write_text(
        json.dumps({r["query"]: {"first": r["first"], "scores": r["scores"], "hits": r["hits"]}
                    for r in results}, ensure_ascii=False),
        encoding="utf-8",
    )
    text = "\n".join(summary)
    print(text)
    print("::notice::" + text.replace("%", "%25").replace("\n", "%0A"))


if __name__ == "__main__":
    main()
