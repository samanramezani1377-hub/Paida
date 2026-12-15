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
from datetime import date
from pathlib import Path

MODEL = "BAAI/bge-reranker-v2-m3"
RELEVANT = 0.5
TOP = 5
OUT = Path("judged")
# Queries likely to need current information. Freshness is audited separately
# from semantic relevance so the two signals are never conflated.
TIMELY = (
    "امروز", "فردا", "امشب", "دیشب", "این ماه", "ماه جاری", "اخبار",
    "قیمت", "نتایج", "نتیجه", "امسال", "جدید", "آخرین", "به‌روز", "به روز",
    "نرخ", "تقویم", "تعطیلی", "زنده", "پخش زنده", "ثبت نام", "ثبت‌نام",
    "مهلت", "کارنامه", "جدول", "کنکور", "آزمون", "امتحان", "انتخاب رشته",
)
YEAR_PATTERN = re.compile(r"(?<!\d)(13\d{2}|14\d{2}|19\d{2}|20\d{2})(?!\d)")
DIGITS = str.maketrans("۰۱۲۳۴۵۶۷۸۹٠١٢٣٤٥٦٧٨٩", "01234567890123456789")


def current_persian_year(today=None):
    today = today or date.today()
    # Approximate Nowruz boundary; sufficient for year-level freshness auditing.
    return today.year - (621 if (today.month, today.day) >= (3, 21) else 622)


def is_time_sensitive(query):
    return any(term in query for term in TIMELY)


def freshness_evidence(hit, today=None):
    title_years = [int(value) for value in YEAR_PATTERN.findall(hit.get("title", "").translate(DIGITS))]
    excerpt_years = [int(value) for value in YEAR_PATTERN.findall(hit.get("excerpt", "").translate(DIGITS))]
    years = title_years or excerpt_years
    source = "title" if title_years else "excerpt" if excerpt_years else None
    if not years:
        return {"status": "undated", "year": None, "source": None}

    def to_persian_year(year):
        if 1300 <= year <= 1499:
            return year
        if 1900 <= year <= 2099:
            return year - 621
        return None

    dated = [(year, to_persian_year(year)) for year in years]
    dated = [(year, py) for year, py in dated if py is not None]
    if not dated:
        return {"status": "undated", "year": None, "source": source}
    year, persian_year = max(dated, key=lambda item: item[1])
    status = "current" if persian_year >= current_persian_year(today) else "old"
    return {"status": status, "year": year, "source": source}


def first_freshness_state(row):
    if not row["hits"]:
        return "no_result"
    evidence = row.get("freshness", [])
    return evidence[0].get("status", "undated") if evidence else "undated"


def freshness_audit(rows):
    timely = [r for r in rows if r.get("time_sensitive", is_time_sensitive(r["query"]))]
    if not timely:
        return ["time-sensitive queries 0; no freshness audit applicable"]

    states = [first_freshness_state(row) for row in timely]
    current = states.count("current")
    old = states.count("old")
    undated = states.count("undated")
    no_result = states.count("no_result")
    top5_current = sum(
        any(item.get("status") == "current" for item in r.get("freshness", [])[:5])
        for r in timely
    )
    lines = [
        f"time-sensitive queries {len(timely)}; first result: current-year evidence "
        f"{current}, older-year evidence {old}, undated {undated}, no result {no_result}",
        f"top five contain at least one current-year date: {top5_current}/{len(timely)}",
    ]
    for row, state in zip(timely, states):
        if state in ("old", "undated", "no_result"):
            evidence_list = row.get("freshness", [])
            evidence = evidence_list[0] if evidence_list else {}
            year = evidence.get("year")
            source = evidence.get("source") or "-"
            title = row["hits"][0]["title"][:100] if row["hits"] else "no results"
            lines.append(
                f"{state}: {row['query']} | year={year if year is not None else '-'} "
                f"source={source} | {title}"
            )
    return lines


def passages(hit):
    """The title alone, and with the start of the text. The better score wins,
    so menus at the top of a page cannot hide a title that answers."""
    return hit["title"], f"{hit['title']}\n{hit.get('excerpt', '')}"


def key(query, text):
    joined = "\0".join((MODEL, query, text))
    return hashlib.sha1(joined.encode("utf-8")).hexdigest()


def score_all(results):
    previous = Path("previous/scores.json")
    checkpoint = OUT / "scores.json"
    cache = {}
    if previous.exists():
        cache.update(json.loads(previous.read_text(encoding="utf-8")))
    if checkpoint.exists():
        cache.update(json.loads(checkpoint.read_text(encoding="utf-8")))

    wanted = {
        key(r["query"], text): (r["query"], text)
        for r in results
        for h in r["hits"]
        for text in passages(h)
    }
    todo = [k for k in wanted if k not in cache]
    print(
        f"{len(wanted)} pairs, {len(todo)} not judged before; "
        "workers=2, batch_size=32, max_in_flight=64",
        flush=True,
    )

    def save_checkpoint():
        checkpoint.parent.mkdir(parents=True, exist_ok=True)
        temporary = checkpoint.with_suffix(".json.tmp")
        temporary.write_text(
            json.dumps(cache, ensure_ascii=False, separators=(",", ":")),
            encoding="utf-8",
        )
        temporary.replace(checkpoint)

    if todo:
        import torch
        from sentence_transformers import CrossEncoder

        # Two CPU workers; one intra-op thread per worker avoids CPU oversubscription.
        torch.set_num_threads(1)
        model = CrossEncoder(MODEL, max_length=256, device="cpu")
        pool = model.start_multi_process_pool(target_devices=["cpu", "cpu"])
        try:
            # Each wave feeds one 32-item chunk to each worker. The completed
            # 64-item wave is checkpointed before any further work begins.
            for start in range(0, len(todo), 64):
                batch = todo[start : start + 64]
                scores = model.predict(
                    [wanted[k] for k in batch],
                    batch_size=32,
                    pool=pool,
                    chunk_size=32,
                    show_progress_bar=False,
                )
                cache.update({k: round(float(s), 4) for k, s in zip(batch, scores)})
                save_checkpoint()
                print(
                    f"checkpoint saved: {min(start + len(batch), len(todo))}/{len(todo)}",
                    flush=True,
                )
        finally:
            model.stop_multi_process_pool(pool)
    else:
        save_checkpoint()

    return {k: cache[k] for k in wanted}

def measure(rows):
    n = max(len(rows), 1)
    any_relevant = sum(1 for r in rows if r["first"])
    mrr = sum(1 / r["first"] for r in rows if r["first"]) / n
    p5 = sum(sum(s >= RELEVANT for s in r["scores"][:5]) / 5 for r in rows) / n
    top1 = sum(1 for r in rows if r["scores"] and r["scores"][0] >= RELEVANT)
    return (f"relevant in top {TOP} {any_relevant}/{len(rows)}, first result relevant "
            f"{top1}/{len(rows)}, share of top 5 relevant {p5:.2f}, MRR {mrr:.3f}")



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
    # Judge every query in the evaluation set; only the top TOP hits per query.
    results = [{**r, "hits": r["hits"][:TOP]} for r in results]
    query_texts = [r["query"] for r in results]
    if len(query_texts) != len(set(query_texts)):
        raise ValueError("Duplicate query texts found in report/results.json")
    scores = score_all(results)
    for r in results:
        r["scores"] = [max(scores[key(r["query"], t)] for t in passages(h)) for h in r["hits"]]
        r["first"] = next((i for i, s in enumerate(r["scores"], 1) if s >= RELEVANT), None)
        r["time_sensitive"] = is_time_sensitive(r["query"])
        r["freshness"] = [freshness_evidence(h) for h in r["hits"]]
    groups = defaultdict(list)
    for r in results:
        groups[r["category"]].append(r)
    summary = [measure(results), freshness_audit(results)[0]]
    summary += [f"{name}: {measure(rows)}" for name, rows in groups.items()]
    summary += [
        f"freshness {name}: " + ", ".join(
            f"{state} {sum(1 for r in rows if r.get('time_sensitive') and first_freshness_state(r) == state)}"
            for state in ("current", "old", "undated", "no_result")
        )
        for name, rows in groups.items() if any(r.get("time_sensitive") for r in rows)
    ]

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
    freshness_lines = freshness_audit(results)
    report = "## Summary\n\n```\n" + "\n".join(summary) + "\n```\n\n"
    report += "## Freshness audit (explicit year evidence)\n\n```\n"
    report += "\n".join(freshness_lines) + "\n```\n\n"
    report += f"## No relevant result ({len(weak)})\n\n```\n"
    report += "\n".join(block(r) for r in weak) + "\n```\n\n"
    report += "## Every other query\n\n```\n"
    report += "\n".join(block(r) for r in results if r["first"]) + "\n```\n"
    (OUT / "judged.md").write_text(report, encoding="utf-8")
    (OUT / "summary.md").write_text("\n".join(summary) + "\n", encoding="utf-8")
    (OUT / "scores.json").write_text(json.dumps(scores))
    (OUT / "judged.json").write_text(
        json.dumps({r["query"]: {
            "first": r["first"], "scores": r["scores"], "hits": r["hits"],
            "time_sensitive": r["time_sensitive"], "freshness": r["freshness"],
        } for r in results}, ensure_ascii=False),
        encoding="utf-8",
    )
    text = "\n".join(summary)
    print(text)
    print("::notice::" + text.replace("%", "%25").replace("\n", "%0A"))


if __name__ == "__main__":
    main()
