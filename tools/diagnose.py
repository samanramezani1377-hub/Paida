"""Why does a site have few or no pages? Shows what is stored about it and what
it answers now. Follows robots.txt; nothing is written to the data."""

import re
import sqlite3
import subprocess
import urllib.robotparser
from urllib.parse import urljoin

SITES = ["jobinja.ir", "drdr.ir", "www.beytoote.com", "www.delgarm.com",
         "sarashpazpapion.com", "jobvision.ir"]
AGENT = "PaidaBot"


def curl(url):
    """One request without following redirects."""
    done = subprocess.run(
        ["curl", "-s", "-m", "20", "-A", f"{AGENT}/0.1 (+https://github.com/samanramezani1377-hub/Paida)",
         "-D", "-", "-o", "/tmp/body", "--compressed", url],
        capture_output=True, text=True, errors="replace")
    if done.returncode:
        return f"curl error {done.returncode}", {}, ""
    lines = done.stdout.strip().splitlines()
    headers = dict((k.lower(), v.strip()) for k, v in
                   (line.split(":", 1) for line in lines[1:] if ":" in line))
    with open("/tmp/body", "rb") as f:
        return lines[0], headers, f.read().decode("utf-8", "replace")


def describe(url, rules):
    if not rules.can_fetch(AGENT, url):
        return [f"  {url} -> blocked by robots.txt"]
    status, headers, body = curl(url)
    title = re.search(r"<title[^>]*>(.*?)</title>", body, re.S | re.I)
    canonical = re.search(r"<link[^>]+rel=[\"']canonical[\"'][^>]*>", body, re.I)
    meta = re.search(r"<meta[^>]+name=[\"']robots[\"'][^>]*>", body, re.I)
    text = re.sub(r"<(script|style)\b.*?</\1>|<[^>]+>", " ", body, flags=re.S | re.I)
    text = " ".join(text.split())
    lines = [f"  {url} -> {status}; bytes {len(body.encode())}; links {body.count('<a ')}"]
    for name in ("location", "content-type", "x-robots-tag", "server"):
        if name in headers:
            lines.append(f"    {name}: {headers[name][:200]}")
    if title:
        lines.append(f"    title: {' '.join(title.group(1).split())[:150]}")
    for found in (canonical, meta):
        if found:
            lines.append(f"    {found.group(0)[:200]}")
    lines.append(f"    text: {text[:250]}")
    return lines


def main():
    db = sqlite3.connect("data/paida.db")
    out = []
    for site in SITES:
        bare = site.removeprefix("www.")
        where = "FROM urls WHERE host IN (?, ?)"
        args = (bare, "www." + bare)
        counts = db.execute(
            f"SELECT COUNT(*), COUNT(fetched_at), COUNT(text_z) {where}", args).fetchone()
        out += [f"## {bare}", "```", "known %d, fetched %d, stored %d" % counts]
        out += [f"  error: {e} x{n}" for e, n in db.execute(
            f"SELECT error, COUNT(*) {where} AND error IS NOT NULL "
            "GROUP BY 1 ORDER BY 2 DESC LIMIT 5", args)]
        root = f"https://{site}/"
        robots = curl(urljoin(root, "/robots.txt"))
        rules = urllib.robotparser.RobotFileParser()
        rules.parse(robots[2].splitlines() if " 200" in robots[0] else [])
        out.append(f"robots.txt: {robots[0]}")
        samples = [u for (u,) in db.execute(
            f"SELECT url {where} AND fetched_at IS NOT NULL ORDER BY depth, url LIMIT 3", args)]
        for url in dict.fromkeys([root] + samples):
            out += describe(url, rules)
        out.append("```")
    with open("diagnose.md", "w", encoding="utf-8") as f:
        f.write("\n".join(out) + "\n")
    print("\n".join(out))


if __name__ == "__main__":
    main()
