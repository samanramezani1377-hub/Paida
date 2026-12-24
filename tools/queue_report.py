"""How the URL queue is spread over hosts, and what takes the space. Read only."""

import os
import sqlite3
import subprocess

db = sqlite3.connect("file:data/paida.db?mode=ro", uri=True)


lines = []


def notice(text):
    lines.append(text)


counts = sorted(
    (
        (n, host)
        for host, n in db.execute(
            "SELECT host, COUNT(*) FROM urls WHERE fetched_at IS NULL GROUP BY host"
        )
    ),
    reverse=True,
)
total = db.execute("SELECT COUNT(*) FROM urls").fetchone()[0]
waiting = sum(n for n, _ in counts)
notice(f"urls total={total} unread={waiting} hosts_with_unread={len(counts)}")

edges = [0, 10, 100, 500, 1000, 2000, 5000, 20000, 100000]
for low, high in zip(edges, edges[1:] + [float("inf")]):
    group = [n for n, _ in counts if low < n <= high]
    notice(f"hosts with {low + 1}..{high} unread: {len(group)} hosts, {sum(group)} urls")

for cap in (500, 1000, 2000, 5000, 10000):
    over = [n - cap for n, _ in counts if n > cap]
    notice(f"cap {cap}: {len(over)} hosts over it, {sum(over)} urls above it")

notice("largest: " + "; ".join(f"{host}={n}" for n, host in counts[:25]))

try:
    rows = db.execute(
        "SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY 2 DESC LIMIT 14"
    )
    notice("table and index MB: " + "; ".join(f"{a}={b / 1e6:.0f}" for a, b in rows))
except sqlite3.OperationalError as error:
    notice(f"dbstat unavailable: {error}")


def size(command):
    """Bytes that a shell command writes."""
    out = subprocess.run(
        f"set -o pipefail; {command} | wc -c",
        shell=True,
        executable="/bin/bash",
        capture_output=True,
        text=True,
        check=True,
    )
    return int(out.stdout)


files = sum(
    os.path.getsize(os.path.join(root, name))
    for root, _, names in os.walk("data")
    for name in names
)
database = os.path.getsize("data/paida.db")
notice(f"MB on disk: all={files / 1e6:.0f} database={database / 1e6:.0f}")
notice(f"MB compressed: database={size('gzip -1 -c data/paida.db') / 1e6:.0f}")
notice(f"MB compressed: all={size('tar -c data | gzip -1') / 1e6:.0f}")

# GitHub keeps only 10 notices for a step, so send everything as one.
print("::notice::" + "%0A".join(lines))
