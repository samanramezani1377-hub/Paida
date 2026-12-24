"""Sample pages of the hosts with the longest queues, to judge them. Read only."""

import sqlite3
from urllib.parse import unquote

db = sqlite3.connect("file:data/paida.db?mode=ro", uri=True)

hosts = db.execute(
    "SELECT host, COUNT(*) FROM urls WHERE fetched_at IS NULL "
    "GROUP BY host ORDER BY 2 DESC LIMIT 40"
).fetchall()

out = ["# Largest queues", ""]
for host, unread in hosts:
    known, stored, queries = db.execute(
        "SELECT COUNT(*), COUNT(text_z), SUM(instr(url, '?') > 0) FROM urls WHERE host = ?",
        (host,),
    ).fetchone()
    out.append(f"## {host}")
    out.append(f"unread {unread}, stored {stored}, known {known}, with ?query {queries}")
    out.append("")
    out.append("stored:")
    for url, title in db.execute(
        "SELECT url, title FROM urls WHERE host = ? AND text_z IS NOT NULL "
        "ORDER BY hash LIMIT 6",
        (host,),
    ):
        out.append(f"- {(title or '')[:90]} | {unquote(url)[:120]}")
    out.append("queued:")
    for (url,) in db.execute(
        "SELECT url FROM urls WHERE host = ? AND fetched_at IS NULL "
        "ORDER BY substr(url, -7) LIMIT 6",
        (host,),
    ):
        out.append(f"- {unquote(url)[:120]}")
    out.append("")

with open("queue.md", "w", encoding="utf-8") as report:
    report.write("\n".join(out))
