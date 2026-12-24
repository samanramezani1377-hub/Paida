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
# Keep in step with HOST_MARKS in src/spam.rs. The model reads only the words,
# so it rates a fluent page on a hijacked domain as relevant.
SPAM_HOST = re.compile(
    "backlink|1xbet|xborobet|shartbandi|onlinecasino|viagra|"
    "(?<!spe)(?<!so)(?<!commer)(?<!offi)(?<!finan)(?<!artifi)(?<!ra)(?<!provin)cialis|"
    "levitra|baclofen|cymbalta|tramadol|canadianpharm|withoutdoctor|withoutprescription"
)


def is_spam_url(url):
    return bool(SPAM_HOST.search(url.split("/")[2].lower() if "//" in url else ""))
# Queries likely to need current information. Freshness is audited separately
# from semantic relevance so the two signals are never conflated.
TIMELY = (
    "امروز", "فردا", "امشب", "دیشب", "این ماه", "ماه جاری", "اخبار",
    "قیمت", "نتایج", "نتیجه", "امسال", "جدید", "آخرین", "به‌روز", "به روز",
    "نرخ", "تقویم", "تعطیلی", "زنده", "پخش زنده", "ثبت نام", "ثبت‌نام",
    "مهلت", "کارنامه", "جدول", "کنکور", "آزمون", "امتحان", "انتخاب رشته",
)
YEAR_PATTERN = re.compile(r"(?<!\d)(13\d{2}|14\d{2}|19\d{2}|20\d{2})(?!\d)")
YEAR_CONTEXT = re.compile(r"(?:سال|سالِ)\s*(13\d{2}|14\d{2}|19\d{2}|20\d{2})")
GREGORIAN_YEAR = re.compile(r"(?<!\d)(19\d{2}|20\d{2})(?!\d)")
NUMERIC_DATE = re.compile(r"(?<!\d)(13\d{2}|14\d{2}|19\d{2}|20\d{2})[-/](\d{1,2})[-/](\d{1,2})(?!\d)")
MONTHS = {"فروردین": 1, "اردیبهشت": 2, "خرداد": 3, "تیر": 4, "مرداد": 5, "شهریور": 6,
          "مهر": 7, "آبان": 8, "آذر": 9, "دی": 10, "بهمن": 11, "اسفند": 12}
MONTH_PATTERN = "|".join(MONTHS)
MONTH_DAY = re.compile(rf"(?<!\d)(\d{{1,2}})\s*({MONTH_PATTERN})(?:\s*(13\d{{2}}|14\d{{2}}|19\d{{2}}|20\d{{2}}))?(?!\d)")
DAY_MONTH = re.compile(rf"(?<!\d)({MONTH_PATTERN})\s*(\d{{1,2}})(?:\s*(13\d{{2}}|14\d{{2}}|19\d{{2}}|20\d{{2}}))?(?!\d)")
BARE_YEAR = re.compile(r"(?<!\d)(1[34]\d{2})(?!\d)(?!\s*(?:تومان|ریال|هزار|میلیون))")
DIGITS = str.maketrans("۰۱۲۳۴۵۶۷۸۹٠١٢٣٤٥٦٧٨٩", "01234567890123456789")
FARVARDIN_1405 = 20533


def jalali_epoch_day(year, month, day):
    before_month = (month - 1) * 31 - max(month - 7, 0)
    return FARVARDIN_1405 + (year - 1405) * 1461 // 4 + before_month + day - 1


def explicit_year(value):
    year = int(value)
    if 1300 <= year <= 1499:
        return year
    if 1990 <= year <= 2099:
        return year - 621
    return None


def date_evidence(text, today, full_only=False):
    """The Jalali year a text is dated with. With full_only (page text), only a
    complete date counts: a year mentioned in passing says nothing about age."""
    text = text.translate(DIGITS)
    current_year = current_persian_year(today)
    numeric = NUMERIC_DATE.search(text)
    if numeric:
        raw_year, raw_month, raw_day = numeric.groups()
        year = explicit_year(raw_year)
        month, day = int(raw_month), int(raw_day)
        if year is not None and 1 <= month <= 12 and 1 <= day <= (31 if month <= 6 else 30):
            return year
    for pattern, reverse in ((MONTH_DAY, False), (DAY_MONTH, True)):
        found = pattern.finditer(text)
        # Group 3 is the year.
        match = next((m for m in found if m.group(3) or not full_only), None)
        if not match:
            continue
        if reverse:
            month, day, year = match.groups()
            month, day = MONTHS[month], int(day)
        else:
            day, month, year = match.groups()
            day, month = int(day), MONTHS[month]
        if not 1 <= day <= (31 if month <= 6 else 30):
            continue
        if year:
            py = explicit_year(year)
            if py is None: continue
        else:
            today_epoch = (today - date(1970, 1, 1)).days
            candidates = [y for y in (current_year, current_year - 1)
                if jalali_epoch_day(y, month, day) <= today_epoch + 1]
            if not candidates: continue
            py = max(candidates)
        return py
    if full_only:
        return None
    match = YEAR_CONTEXT.search(text)
    if match:
        return explicit_year(match.group(1))
    match = GREGORIAN_YEAR.search(text)
    return explicit_year(match.group(1)) if match else None


def title_year(title, today):
    """The latest recent Jalali year written alone in a title."""
    newest = current_persian_year(today) + 1
    years = [int(y) for y in BARE_YEAR.findall(title.translate(DIGITS))]
    return max((y for y in years if 1390 <= y <= newest), default=None)


def current_persian_year(today=None):
    today = today or date.today()
    # Approximate Nowruz boundary; sufficient for year-level freshness auditing.
    return today.year - (621 if (today.month, today.day) >= (3, 21) else 622)


def is_time_sensitive(query):
    return any(term in query for term in TIMELY)


def freshness_evidence(hit, today=None):
    today = today or date.today()
    title = hit.get("title", "")
    evidence = date_evidence(title, today)
    if evidence is None:
        evidence = title_year(title, today)
    source = "title"
    if evidence is None:
        evidence = date_evidence(hit.get("excerpt", ""), today, full_only=True)
        source = "excerpt"
    if evidence is None:
        return {"status": "undated", "year": None, "source": None}
    status = "current" if evidence >= current_persian_year(today) else "old"
    return {"status": status, "year": evidence, "source": source}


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
        r["scores"] = [
            0.0 if is_spam_url(h["url"]) else max(scores[key(r["query"], t)] for t in passages(h))
            for h in r["hits"]
        ]
        r["first"] = next((i for i, s in enumerate(r["scores"], 1) if s >= RELEVANT), None)
        r["time_sensitive"] = is_time_sensitive(r["query"])
        r["freshness"] = [freshness_evidence(h) for h in r["hits"]]
    groups = defaultdict(list)
    for r in results:
        groups[r["category"]].append(r)
    summary = [measure(results), freshness_audit(results)[0]]
    spam_hits = sum(is_spam_url(h["url"]) for r in results for h in r["hits"])
    summary.append(f"spam domains in top {TOP}: {spam_hits}")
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
    report += "## Freshness audit (explicit or inferred Jalali date evidence)\n\n```\n"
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
