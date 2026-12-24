#!/usr/bin/env python3
"""Logical, reversible SQLite Delta used in production by paida_delta_runtime."""
import base64, hashlib, json, time

BATCH = 2048


def q(name):
    return '"' + name.replace('"', '""') + '"'


def tables(db):
    result = []
    for name, sql in db.execute("SELECT name,sql FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"):
        if name in ("delta_change_log", "index_tombstones", "paida_meta"):
            # Tantivy's durable work queue is operational state, not part of the
            # logical SQLite generation being compared by Delta.
            continue
        if sql and sql.lstrip().upper().startswith("CREATE VIRTUAL TABLE"):
            continue
        result.append(name)
    return result


def pk_cols(db, table):
    info = db.execute(f"PRAGMA table_info({q(table)})").fetchall()
    return [r[1] for r in sorted(info, key=lambda x:x[5]) if r[5] > 0]


def cols(db, table):
    return [r[1] for r in db.execute(f"PRAGMA table_info({q(table)})")]


def enc(v):
    return {"$bytes": base64.b64encode(v).decode()} if isinstance(v, bytes) else v


def dec(v):
    return base64.b64decode(v["$bytes"]) if isinstance(v, dict) and set(v)=={"$bytes"} else v


def row_bytes(row):
    return json.dumps([enc(v) for v in row], sort_keys=True, separators=(",",":"), ensure_ascii=False).encode()


def stream_rows(db, table, keys):
    cur = db.execute(f"SELECT * FROM {q(table)} ORDER BY " + ",".join(q(k) for k in keys))
    while True:
        batch = cur.fetchmany(BATCH)
        if not batch:
            break
        yield from (tuple(r) for r in batch)


def digest(db):
    h = hashlib.sha256()
    counts = {}
    for table in tables(db):
        keys = pk_cols(db, table)
        n = db.execute(f"SELECT COUNT(*) FROM {q(table)}").fetchone()[0]
        if not keys:
            if n:
                raise RuntimeError(f"Populated table has no primary key: {table}")
            counts[table] = 0
            continue
        count = 0
        h.update(table.encode())
        for row in stream_rows(db, table, keys):
            h.update(row_bytes(row)); h.update(b"\n"); count += 1
        counts[table] = count
    return h.hexdigest(), counts


def create_delta_packages(base, target, forward_path, reversible_path):
    """Build both test Delta formats and both generation digests in one table scan."""
    forward_counts = {"insert": 0, "update": 0, "delete": 0, "tables": 0}
    reverse_counts = {"insert": 0, "update": 0, "delete": 0, "tables": 0}
    if set(tables(base)) != set(tables(target)):
        raise RuntimeError("Schema differs; schema migrations need a separate versioned protocol")
    base_hash, target_hash = hashlib.sha256(), hashlib.sha256()
    with forward_path.open("w", encoding="utf-8") as forward, reversible_path.open("w", encoding="utf-8") as reversible:
        for table in tables(base):
            keys = pk_cols(base, table)
            if not keys:
                if base.execute(f"SELECT COUNT(*) FROM {q(table)}").fetchone()[0]:
                    raise RuntimeError(f"Cannot safely diff table without PK: {table}")
                continue
            forward_counts["tables"] += 1
            reverse_counts["tables"] += 1
            base_hash.update(table.encode())
            target_hash.update(table.encode())
            names = cols(base, table)
            positions = [names.index(k) for k in keys]
            left = iter(stream_rows(base, table, keys))
            right = iter(stream_rows(target, table, keys))
            before, after = next(left, None), next(right, None)
            while before is not None or after is not None:
                if before is None:
                    op, old, new = "insert", None, after
                    after = next(right, None)
                elif after is None:
                    op, old, new = "delete", before, None
                    before = next(left, None)
                else:
                    old_key = tuple(before[i] for i in positions)
                    new_key = tuple(after[i] for i in positions)
                    if old_key < new_key:
                        op, old, new = "delete", before, None
                        before = next(left, None)
                    elif new_key < old_key:
                        op, old, new = "insert", None, after
                        after = next(right, None)
                    else:
                        old, new = before, after
                        before, after = next(left, None), next(right, None)
                        if old == new:
                            base_hash.update(row_bytes(old)); base_hash.update(b"\n")
                            target_hash.update(row_bytes(new)); target_hash.update(b"\n")
                            continue
                        op = "update"
                if old is not None:
                    base_hash.update(row_bytes(old)); base_hash.update(b"\n")
                if new is not None:
                    target_hash.update(row_bytes(new)); target_hash.update(b"\n")
                forward_counts[op] += 1
                reverse_counts[op] += 1
                forward_row = new if op != "delete" else old
                forward_op = "delete" if op == "delete" else "upsert"
                forward.write(json.dumps(
                    {"t": table, "o": forward_op, "c": names, "p": keys,
                     "r": [enc(v) for v in forward_row]},
                    separators=(",", ":"), ensure_ascii=False) + "\n")
                reversible.write(json.dumps(
                    {"t": table, "o": op, "c": names, "p": keys,
                     "before": None if old is None else [enc(v) for v in old],
                     "after": None if new is None else [enc(v) for v in new]},
                    separators=(",", ":"), ensure_ascii=False) + "\n")
    return {
        "forward_counts": forward_counts,
        "reversible_counts": reverse_counts,
        "base_hash": base_hash.hexdigest(),
        "target_hash": target_hash.hexdigest(),
    }


def address_variants(url):
    """Mirror of address_variants in src/store.rs: the addresses anchor text applies to."""
    _, sep, rest = url.partition("://")
    host, slash, path = rest.partition("/")
    if not sep or not slash or path:
        return [url]
    bare = host[4:] if host.startswith("www.") else host
    return [f"{s}://{w}{bare}/" for s in ("https", "http") for w in ("", "www.")]


def apply_reversible_delta(db, path, direction="forward", rollback_after=None, target_generation=None,
                           expected_digest=None):
    """Apply a reversible Delta forward or backward, refusing an unexpected base row."""
    if direction not in ("forward", "reverse"):
        raise ValueError("direction must be forward or reverse")
    db.execute("PRAGMA foreign_keys=OFF")
    # Keep index work outside the logical Delta rows: it must survive a crash
    # after SQLite commit and be consumed only after Tantivy commits.
    db.execute("""CREATE TABLE IF NOT EXISTS index_tombstones(
        url TEXT PRIMARY KEY, created_at INTEGER NOT NULL)""")
    db.execute("""CREATE TABLE IF NOT EXISTS paida_meta(
        key TEXT PRIMARY KEY, value TEXT NOT NULL)""")
    db.execute("BEGIN IMMEDIATE")
    applied = 0
    try:
        with path.open(encoding="utf-8") as src:
            for line in src:
                item = json.loads(line)
                table, columns, keys, op = item["t"], item["c"], item["p"], item["o"]
                before = None if item["before"] is None else tuple(dec(v) for v in item["before"])
                after = None if item["after"] is None else tuple(dec(v) for v in item["after"])
                if direction == "forward":
                    expected, desired = before, after
                else:
                    expected, desired = after, before
                key_values = tuple((desired if desired is not None else expected)[columns.index(k)] for k in keys)
                # URLs and anchor text affect the Tantivy document. Queue the
                # owning URL before any insert/update/delete; the queue is
                # durable in the same SQLite transaction as the Delta.
                owners = []
                if table == "urls" and "url" in keys:
                    owners = [key_values[keys.index("url")]]
                elif table == "anchors" and "target" in keys:
                    owners = address_variants(key_values[keys.index("target")])
                for owner_url in owners:
                    db.execute(
                        "INSERT INTO index_tombstones(url, created_at) VALUES(?, ?) "
                        "ON CONFLICT(url) DO UPDATE SET created_at=excluded.created_at",
                        (owner_url, int(time.time())))
                where = " AND ".join(q(k) + "=?" for k in keys)
                current = db.execute(f"SELECT {','.join(q(c) for c in columns)} FROM {q(table)} WHERE {where}", key_values).fetchone()
                if expected is None:
                    if current is not None:
                        raise RuntimeError(f"{direction} Delta conflict: expected absent row in {table} for {key_values}")
                elif current is None or tuple(current) != expected:
                    raise RuntimeError(f"{direction} Delta conflict: current row differs from expected image in {table} for {key_values}")
                if desired is None:
                    db.execute(f"DELETE FROM {q(table)} WHERE {where}", key_values)
                else:
                    non_keys = [c for c in columns if c not in keys]
                    conflict = ",".join(q(k) for k in keys)
                    if non_keys:
                        sets = ",".join(q(c) + "=excluded." + q(c) for c in non_keys)
                        sql = (f"INSERT INTO {q(table)} ({','.join(q(c) for c in columns)}) "
                               f"VALUES ({','.join('?' for _ in columns)}) ON CONFLICT ({conflict}) DO UPDATE SET {sets}")
                    else:
                        sql = (f"INSERT OR IGNORE INTO {q(table)} ({','.join(q(c) for c in columns)}) "
                               f"VALUES ({','.join('?' for _ in columns)})")
                    db.execute(sql, desired)
                applied += 1
                if rollback_after is not None and applied >= rollback_after:
                    db.rollback()
                    return applied
        violations = db.execute("PRAGMA foreign_key_check").fetchall()
        if violations:
            raise RuntimeError(f"foreign_key_check failed after {direction}: {len(violations)} violations")
        # Verified inside the transaction: a mismatch rolls back rows, queue and marker.
        if expected_digest is not None:
            actual = digest(db)[0]
            if actual != expected_digest:
                raise RuntimeError(f"logical generation digest mismatch: expected={expected_digest}, actual={actual}")
        if target_generation is not None:
            db.execute(
                "INSERT INTO paida_meta(key, value) VALUES('generation', ?) "
                "ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                (target_generation,))
        db.commit()
    except Exception:
        db.rollback()
        raise
    finally:
        db.execute("PRAGMA foreign_keys=ON")
    return applied
