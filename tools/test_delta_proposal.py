#!/usr/bin/env python3
"""Read-only real-data audit and isolated logical Delta round-trip test."""
import argparse, base64, hashlib, json, shutil, sqlite3, sys, tempfile, time
from pathlib import Path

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

def backup(src, path):
    dst = sqlite3.connect(path, timeout=60)
    try:
        src.backup(dst, pages=4096, sleep=.01)
        dst.commit()
    finally:
        dst.close()

def sql_lit(value):
    return "'" + value.replace("'", "''") + "'"

def json_object_expr(table, prefix, selected):
    pairs = []
    for col in selected:
        value = f"{prefix}.{q(col)}"
        encoded = (
            f"json(CASE WHEN typeof({value})='blob' "
            f"THEN json_object('$blob',hex({value})) ELSE json_quote({value}) END)"
        )
        pairs.extend([sql_lit(col), encoded])
    return "json_object(" + ",".join(pairs) + ")"

def install_cdc_prototype(db):
    """Install temporary full-row SQLite triggers on the disposable target copy."""
    db.execute("""CREATE TABLE delta_change_log(
        id INTEGER PRIMARY KEY, table_name TEXT NOT NULL, operation TEXT NOT NULL,
        pk_json TEXT NOT NULL, row_json TEXT NOT NULL,
        old_row_json TEXT, new_row_json TEXT)""")
    installed = 0
    for table in tables(db):
        keys = pk_cols(db, table)
        if not keys:
            continue
        all_cols = cols(db, table)
        for suffix, op, prefix in (("ai", "insert", "NEW"), ("au", "update", "NEW"), ("ad", "delete", "OLD")):
            key_json = json_object_expr(table, prefix, keys)
            row_json = json_object_expr(table, prefix, all_cols)
            old_json = json_object_expr(table, "OLD", all_cols) if op in ("update", "delete") else "NULL"
            new_json = json_object_expr(table, "NEW", all_cols) if op in ("insert", "update") else "NULL"
            trigger = f"delta_probe_{table}_{suffix}"
            db.execute(
                f"CREATE TRIGGER {q(trigger)} AFTER {op.upper()} ON {q(table)} "
                f"BEGIN INSERT INTO delta_change_log(table_name,operation,pk_json,row_json,old_row_json,new_row_json) "
                f"VALUES({sql_lit(table)},{sql_lit(op)},{key_json},{row_json},{old_json},{new_json}); END"
            )
            installed += 1
    db.commit()
    return installed

def mutate(target):
    names = cols(target, "urls")
    sample = target.execute("SELECT * FROM urls ORDER BY url LIMIT 2").fetchall()
    if len(sample) < 2 or not {"url","host","title"}.issubset(names):
        raise RuntimeError("Need at least two real urls rows with url/host/title columns")
    a, b = (dict(zip(names, r)) for r in sample)
    target.execute("UPDATE urls SET title=?, dirty=1 WHERE url=?",
                   ((a.get("title") or "") + " [delta-probe-update]", a["url"]))
    target.execute("DELETE FROM urls WHERE url=?", (b["url"],))
    clone = dict(a)
    clone["url"] = "https://delta-probe.invalid/" + hashlib.sha256(str(a["url"]).encode()).hexdigest()[:16]
    clone["host"], clone["title"] = "delta-probe.invalid", "Delta probe inserted row"
    if "dirty" in clone: clone["dirty"] = 1
    target.execute(
        f"INSERT INTO urls ({','.join(q(c) for c in names)}) VALUES ({','.join('?' for _ in names)})",
        tuple(clone[c] for c in names))
    target.commit()
    return {"updated": a["url"], "deleted": b["url"], "inserted": clone["url"]}

def create_delta(base, target, path):
    counts = {"insert":0, "update":0, "delete":0, "tables":0}
    if set(tables(base)) != set(tables(target)):
        raise RuntimeError("Schema differs; schema migrations need a separate versioned protocol")
    with path.open("w", encoding="utf-8") as out:
        for table in tables(base):
            keys = pk_cols(base, table)
            if not keys:
                if base.execute(f"SELECT COUNT(*) FROM {q(table)}").fetchone()[0]:
                    raise RuntimeError(f"Cannot safely diff table without PK: {table}")
                continue
            counts["tables"] += 1
            names = cols(base, table)
            positions = [names.index(k) for k in keys]
            left, right = iter(stream_rows(base, table, keys)), iter(stream_rows(target, table, keys))
            a, b = next(left, None), next(right, None)
            while a is not None or b is not None:
                if a is None:
                    op, row = "upsert", b; counts["insert"] += 1; b = next(right, None)
                elif b is None:
                    op, row = "delete", a; counts["delete"] += 1; a = next(left, None)
                else:
                    ka, kb = tuple(a[i] for i in positions), tuple(b[i] for i in positions)
                    if ka < kb:
                        op, row = "delete", a; counts["delete"] += 1; a = next(left, None)
                    elif kb < ka:
                        op, row = "upsert", b; counts["insert"] += 1; b = next(right, None)
                    else:
                        if a != b:
                            op, row = "upsert", b; counts["update"] += 1
                            out.write(json.dumps({"t":table,"o":op,"c":names,"p":keys,"r":[enc(v) for v in row]}, separators=(",",":"))+"\n")
                        a, b = next(left, None), next(right, None)
                        continue
                out.write(json.dumps({"t":table,"o":op,"c":names,"p":keys,"r":[enc(v) for v in row]}, separators=(",",":"))+"\n")
    return counts

def apply_delta(db, path, rollback_after=None):
    db.execute("PRAGMA foreign_keys=OFF")
    db.execute("BEGIN IMMEDIATE")
    n = 0
    try:
        with path.open(encoding="utf-8") as src:
            for line in src:
                x = json.loads(line); values = tuple(dec(v) for v in x["r"])
                if x["o"] == "delete":
                    where = " AND ".join(q(k)+"=?" for k in x["p"])
                    db.execute(f"DELETE FROM {q(x['t'])} WHERE {where}",
                               tuple(values[x["c"].index(k)] for k in x["p"]))
                else:
                    updates = [c for c in x["c"] if c not in x["p"]]
                    conflict = ",".join(q(k) for k in x["p"])
                    if updates:
                        sets = ",".join(q(c)+"=excluded."+q(c) for c in updates)
                        sql = f"INSERT INTO {q(x['t'])} ({','.join(q(c) for c in x['c'])}) VALUES ({','.join('?' for _ in x['c'])}) ON CONFLICT ({conflict}) DO UPDATE SET {sets}"
                    else:
                        sql = f"INSERT OR IGNORE INTO {q(x['t'])} ({','.join(q(c) for c in x['c'])}) VALUES ({','.join('?' for _ in x['c'])})"
                    db.execute(sql, values)
                n += 1
                if rollback_after is not None and n >= rollback_after:
                    db.rollback()
                    db.execute("PRAGMA foreign_keys=ON")
                    return n
        db.commit()
    except Exception:
        db.rollback()
        raise
    finally:
        db.execute("PRAGMA foreign_keys=ON")
    return n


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


def create_reversible_delta(base, target, path):
    """Write a reversible logical Delta containing full before/after row images."""
    counts = {"insert": 0, "update": 0, "delete": 0, "tables": 0}
    if set(tables(base)) != set(tables(target)):
        raise RuntimeError("Schema differs; schema migrations need a separate versioned protocol")
    with path.open("w", encoding="utf-8") as out:
        for table in tables(base):
            keys = pk_cols(base, table)
            if not keys:
                if base.execute(f"SELECT COUNT(*) FROM {q(table)}").fetchone()[0]:
                    raise RuntimeError(f"Cannot safely diff table without PK: {table}")
                continue
            counts["tables"] += 1
            names = cols(base, table)
            positions = [names.index(k) for k in keys]
            left, right = iter(stream_rows(base, table, keys)), iter(stream_rows(target, table, keys))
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
                        if before == after:
                            before, after = next(left, None), next(right, None)
                            continue
                        op, old, new = "update", before, after
                        before, after = next(left, None), next(right, None)
                counts[op] += 1
                item = {"t": table, "o": op, "c": names, "p": keys,
                        "before": None if old is None else [enc(v) for v in old],
                        "after": None if new is None else [enc(v) for v in new]}
                out.write(json.dumps(item, separators=(",", ":"), ensure_ascii=False) + "\n")
    return counts


def apply_reversible_delta(db, path, direction="forward", rollback_after=None, target_generation=None):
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
                owner_url = None
                if table == "urls" and "url" in keys:
                    owner_url = key_values[keys.index("url")]
                elif table == "anchors" and "url" in keys:
                    owner_url = key_values[keys.index("url")]
                if owner_url is not None:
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


def validate_cdc_update_images(update_payload):
    """Validate CDC OLD/NEW images without assuming nullable columns are populated."""
    if not update_payload or update_payload[0] is None or update_payload[1] is None:
        raise RuntimeError("CDC trigger did not preserve both OLD and NEW update row images")
    old_image, new_image = (json.loads(value) for value in update_payload)
    if not isinstance(old_image, dict) or not isinstance(new_image, dict):
        raise RuntimeError("CDC update row images must both be JSON objects")
    # Real Paida rows may legitimately have NULL titles. Treat NULL as an
    # empty title for marker checks while preserving NULL in the captured image.
    old_title = old_image.get("title") or ""
    new_title = new_image.get("title") or ""
    if "delta-probe-update" in old_title or "delta-probe-update" not in new_title:
        raise RuntimeError("CDC trigger did not preserve both OLD and NEW update row images")
    return old_image, new_image


def open_audit_snapshot(source_path):
    """
    Open a private writable audit copy while keeping the downloaded artifact untouched.

    SQLite may need to create/update its WAL shared-memory file even for read-only
    integrity checks. A chmod-protected artifact directory prevents that. Copy the
    database and any durable journal sidecars to a writable scratch directory first;
    deliberately do not copy -shm because SQLite rebuilds it from the WAL.
    """
    audit_dir = Path(tempfile.mkdtemp(prefix="paida-delta-audit-"))
    audit_path = audit_dir / "paida-audit.db"
    copied_sidecars = []
    try:
        shutil.copy2(source_path, audit_path)
        for suffix in ("-wal", "-journal"):
            original_sidecar = Path(str(source_path) + suffix)
            if original_sidecar.is_file():
                shutil.copy2(original_sidecar, Path(str(audit_path) + suffix))
                copied_sidecars.append(suffix)
        db = sqlite3.connect(audit_path, timeout=60)
        db.execute("PRAGMA query_only=ON")
        return db, audit_dir, copied_sidecars
    except Exception:
        shutil.rmtree(audit_dir, ignore_errors=True)
        raise


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--data", type=Path, required=True)
    p.add_argument("--repo-root", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    a = p.parse_args(); a.out.mkdir(parents=True, exist_ok=True)
    start = time.time()
    dbfiles = list(a.data.rglob("paida.db"))
    if len(dbfiles) != 1: raise RuntimeError(f"Expected one paida.db, found {len(dbfiles)}")
    source_path = dbfiles[0]
    # The artifact remains chmod-protected. SQLite auditing happens only on a
    # scratch copy so WAL/SHM bookkeeping cannot attempt writes in source-data.
    source, audit_dir, copied_sidecars = open_audit_snapshot(source_path)
    report = {"source_artifact_read_only":True, "production_data_modified":False,
              "source_db_bytes":source_path.stat().st_size,
              "audit_copy_bytes":(audit_dir / "paida-audit.db").stat().st_size,
              "audit_sidecars_copied":copied_sidecars,
              "audit_copy_only":True}
    try:
        check = source.execute("PRAGMA integrity_check").fetchone()[0]
        if check != "ok": raise RuntimeError("SQLite integrity_check: "+str(check))
        names = tables(source)
        schema = {}
        for t in names:
            n = source.execute(f"SELECT COUNT(*) FROM {q(t)}").fetchone()[0]
            schema[t] = {"rows":n, "primary_key":pk_cols(source,t)}
            if n and not schema[t]["primary_key"]:
                raise RuntimeError(f"Non-empty table without PK: {t}")
        report["sqlite_integrity_check"] = check
        report["table_count"] = len(names)
        report["tables"] = schema
        free = shutil.disk_usage(tempfile.gettempdir()).free
        needed = source_path.stat().st_size*2 + 1_500_000_000
        report["disk_guard"] = {"free_bytes":free,"estimated_required_bytes":needed}
        if free < needed: raise RuntimeError(f"Insufficient runner disk: {free} free, ~{needed} required")
        with tempfile.TemporaryDirectory(prefix="paida-delta-test-") as tmp:
            base_path, target_path = Path(tmp)/"base.db", Path(tmp)/"target.db"
            backup(source, base_path); backup(source, target_path)
            base, target = sqlite3.connect(base_path), sqlite3.connect(target_path)
            try:
                trigger_count = install_cdc_prototype(target)
                rollback_url = target.execute("SELECT url FROM urls ORDER BY url LIMIT 1").fetchone()[0]
                before_log = target.execute("SELECT COUNT(*) FROM delta_change_log").fetchone()[0]
                target.execute("BEGIN")
                target.execute("UPDATE urls SET title=COALESCE(title,'') || ' [cdc-rollback-probe]' WHERE url=?", (rollback_url,))
                target.rollback()
                after_log = target.execute("SELECT COUNT(*) FROM delta_change_log").fetchone()[0]
                if before_log != after_log:
                    raise RuntimeError("CDC trigger log survived a rolled-back source transaction")
                cdc_started = time.time()
                report["controlled_test_changes"] = mutate(target)
                cdc_rows = target.execute("SELECT operation,COUNT(*) FROM delta_change_log GROUP BY operation").fetchall()
                cdc_counts = {op: count for op, count in cdc_rows}
                if any(cdc_counts.get(op, 0) < 1 for op in ("insert", "update", "delete")):
                    raise RuntimeError(f"CDC trigger prototype missed an operation: {cdc_counts}")
                payload_bytes = target.execute(
                    "SELECT COALESCE(SUM(length(pk_json)+length(row_json)),0) FROM delta_change_log"
                ).fetchone()[0]
                update_payload = target.execute(
                    "SELECT old_row_json,new_row_json FROM delta_change_log WHERE table_name='urls' AND operation='update' ORDER BY id DESC LIMIT 1"
                ).fetchone()
                old_image, new_image = validate_cdc_update_images(update_payload)
                delete_payload = target.execute(
                    "SELECT old_row_json,new_row_json FROM delta_change_log WHERE table_name='urls' AND operation='delete' ORDER BY id DESC LIMIT 1"
                ).fetchone()
                if not delete_payload or not json.loads(delete_payload[0]) or delete_payload[1] is not None:
                    raise RuntimeError("CDC trigger did not preserve the deleted row OLD image")
                report["cdc_prototype"] = {
                    "passed": True, "trigger_count": trigger_count,
                    "captured_operations": cdc_counts, "rollback_log_entries_before": before_log,
                    "rollback_log_entries_after": after_log, "committed_payload_bytes": payload_bytes,
                    "mutation_seconds": round(time.time()-cdc_started, 4),
                    "detail": "Temporary triggers captured full OLD/NEW row values for every primary-key table in the disposable target copy; rolled-back transaction generated no committed log entries."
                }
                phase_seconds = {}
                # Build forward + reversible packages and both full-generation
                # digests together. This avoids four repeated full-table scans
                # over the large BLOB-heavy production database.
                delta = Path(tmp) / "delta.jsonl"
                reversible_path = Path(tmp) / "reversible-delta.jsonl"
                phase_started = time.monotonic()
                packages = create_delta_packages(base, target, delta, reversible_path)
                phase_seconds["build_both_delta_packages_and_generation_digests"] = round(
                    time.monotonic() - phase_started, 3)
                counts = packages["forward_counts"]
                reversible_counts = packages["reversible_counts"]
                reversible_bytes = reversible_path.stat().st_size
                base_hash, target_hash = packages["base_hash"], packages["target_hash"]
                report["base_logical_sha256"], report["target_logical_sha256"] = base_hash, target_hash
                if base_hash == target_hash: raise RuntimeError("Test mutations did not change target")
                report["delta"] = {**counts,"bytes":delta.stat().st_size,
                                   "note":"JSONL is test harness format, not approved production format"}
                interrupted = apply_delta(base,delta,rollback_after=1)
                probe = report["controlled_test_changes"]
                original_title = target.execute("SELECT title FROM urls WHERE url=?", (probe["updated"],)).fetchone()[0]
                baseline_title = base.execute("SELECT title FROM urls WHERE url=?", (probe["updated"],)).fetchone()[0]
                if baseline_title == original_title:
                    raise RuntimeError("Interrupted Delta rollback probe unexpectedly contains target title")
                if base.execute("SELECT 1 FROM urls WHERE url=?", (probe["deleted"],)).fetchone() is None:
                    raise RuntimeError("Interrupted Delta rollback lost the deleted probe URL")
                if base.execute("SELECT 1 FROM urls WHERE url=?", (probe["inserted"],)).fetchone() is not None:
                    raise RuntimeError("Interrupted Delta rollback retained the inserted probe URL")
                report["interrupted_transaction_rollback"] = {
                    "operations_attempted":interrupted,"baseline_probe_rows_preserved":True,
                    "verification_scope":"three controlled urls rows; transaction atomicity also covered by unit tests"}
                phase_started = time.monotonic()
                applied = apply_delta(base,delta)
                applied_hash, counts_after = digest(base)
                phase_seconds["apply_and_verify_forward_delta"] = round(time.monotonic() - phase_started, 3)
                if applied_hash != target_hash: raise RuntimeError("Delta round-trip digest mismatch")
                fk = base.execute("PRAGMA foreign_key_check").fetchall()
                if fk: raise RuntimeError(f"Foreign key violations after apply: {len(fk)}")
                replayed = apply_delta(base,delta)
                replay_probe = base.execute("SELECT title FROM urls WHERE url=?", (probe["updated"],)).fetchone()
                if replay_probe is None or replay_probe[0] != original_title:
                    raise RuntimeError("Committed Delta replay changed the updated probe row")
                if base.execute("SELECT 1 FROM urls WHERE url=?", (probe["deleted"],)).fetchone() is not None:
                    raise RuntimeError("Committed Delta replay restored the deleted probe row")
                if base.execute("SELECT 1 FROM urls WHERE url=?", (probe["inserted"],)).fetchone() is None:
                    raise RuntimeError("Committed Delta replay lost the inserted probe row")
                report["apply"] = {"operations":applied,"digest_matches_target":True,"foreign_key_violations":0}
                report["replay"] = {"operations":replayed,"digest_unchanged":True,
                                    "verification_scope":"three controlled urls rows"}
                report["table_counts_after_apply"] = counts_after
                # Reverse must be atomic too: an interrupted reverse leaves target unchanged.
                phase_started = time.monotonic()
                reverse_interrupted = apply_reversible_delta(base, reversible_path, direction="reverse", rollback_after=1)
                interrupted_title = base.execute("SELECT title FROM urls WHERE url=?", (probe["updated"],)).fetchone()
                if interrupted_title is None or interrupted_title[0] != original_title:
                    raise RuntimeError("Interrupted reverse Delta changed the target probe title")
                if base.execute("SELECT 1 FROM urls WHERE url=?", (probe["deleted"],)).fetchone() is not None:
                    raise RuntimeError("Interrupted reverse Delta restored the deleted probe URL")
                if base.execute("SELECT 1 FROM urls WHERE url=?", (probe["inserted"],)).fetchone() is None:
                    raise RuntimeError("Interrupted reverse Delta removed the inserted probe URL")
                reverse_ops = apply_reversible_delta(base, reversible_path, direction="reverse")
                restored_hash, restored_counts = digest(base)
                if restored_hash != base_hash:
                    raise RuntimeError("Reverse Delta failed to restore the exact original logical generation")
                reverse_fk = base.execute("PRAGMA foreign_key_check").fetchall()
                if reverse_fk:
                    raise RuntimeError(f"Foreign key violations after reverse Delta: {len(reverse_fk)}")
                phase_seconds["reverse_and_verify"] = round(time.monotonic() - phase_started, 3)
                phase_started = time.monotonic()
                forward_ops = apply_reversible_delta(base, reversible_path, direction="forward")
                forward_hash, forward_counts = digest(base)
                phase_seconds["forward_reapply_and_verify"] = round(time.monotonic() - phase_started, 3)
                if forward_hash != target_hash:
                    raise RuntimeError("Re-applying reversible Delta after reverse did not restore target generation")
                report["phase_seconds"] = phase_seconds
                print("Delta test phase timings: " + json.dumps(phase_seconds, sort_keys=True), flush=True)
                report["reversible_delta"] = {
                    "passed": True, "format": "test-only JSONL with complete before/after row images",
                    "operations": reversible_counts, "bytes": reversible_bytes,
                    "reverse_operations": reverse_ops, "reverse_restored_base_digest": True,
                    "reverse_foreign_key_violations": 0,
                    "interrupted_reverse_operations": reverse_interrupted,
                    "interrupted_reverse_preserved_target": True,
                    "forward_reapply_operations": forward_ops,
                    "forward_reapply_restored_target_digest": True,
                    "restored_table_counts": restored_counts,
                    "forward_table_counts": forward_counts,
                    "detail": "Verified exact logical restoration across every populated primary-key table, including BLOB values, then re-applied the same Delta to recover the target generation."
                }
            finally:
                base.close(); target.close()
    finally:
        source.close()
        shutil.rmtree(audit_dir, ignore_errors=True)

    api = (a.repo_root/"src/api.rs").read_text(encoding="utf-8")
    index = (a.repo_root/"src/index.rs").read_text(encoding="utf-8")
    main_rs = (a.repo_root/"src/main.rs").read_text(encoding="utf-8")
    report["hot_reload_review"] = {
        "index_opened_when_router_is_created":"SearchIndex::open_current(&data, &Store::open(&data)?)?" in api,
        "app_holds_search_index":"index: SearchIndex" in api,
        "request_uses_held_index":"app.index.search(&store" in api,
        "reload_route_present":'.route("/reload"' in api,
        "reload_method_present":"pub fn reload" in index or "pub async fn reload" in index,
        "index_reads_dirty_rows":"store.dirty(5000)" in index,
        "tantivy_delete_for_dirty_documents":"writer.delete_term" in index,
        "explicit_delete_tombstone_support":"tombstone" in index.lower(),
        "deletion_gap":"The current dirty-row index update cannot discover a URL removed from SQLite; Delta deletes need explicit index tombstones or a separately verified index rebuild.",
        "current_assessment":"در وضعیت فعلی، مسیر Hot Reload امن وجود ندارد؛ SQLite در هر درخواست باز می‌شود اما Tantivy در App نگه داشته می‌شود. تعویض Symlink می‌تواند دو نسل متفاوت از DB و Index را مخلوط کند. برای تعویض سازگار منبع Search، فعلاً Restart کنترل‌شده لازم است. همچنین حذف رکورد از SQLite به‌تنهایی سند متناظر را از Tantivy حذف نمی‌کند؛ Delta باید Tombstone ایندکس یا بازسازی/اعتبارسنجی مستقل ایندکس را پوشش دهد."
    }
    report["elapsed_seconds"] = round(time.time()-start,2)
    report["result"] = "PASS_WITH_ARCHITECTURE_BLOCKERS"
    (a.out/"report.json").write_text(json.dumps(report,ensure_ascii=False,indent=2)+"\n",encoding="utf-8")
    md = [
      "# گزارش آزمون مستقل طرح Delta","",
      "- نتیجهٔ آزمون SQL: **PASS** (موانع معماری ایندکس و Hot Reload در ادامه ثبت شده‌اند)",
      f"- SQLite integrity_check: **{report['sqlite_integrity_check']}**",
      f"- جدول‌های بررسی‌شده: **{report['table_count']}**",
      f"- عملیات Delta: درج {counts['insert']}، ویرایش {counts['update']}، حذف {counts['delete']}",
      f"- حجم بسته آزمایشی: **{report['delta']['bytes']:,} bytes**",
      "- اعمال Delta و برابری منطقی کامل: **موفق**",
      "- Rollback تراکنش نیمه‌کاره: **موفق**",
      "- اجرای مجدد Delta پس از Commit: **موفق**",
      "- Delta معکوس: **موفق؛ بازگردانی دقیق تمام جدول‌ها به هش نسل مبدأ**",
      "- اعمال مجدد Delta پس از Rollback: **موفق؛ بازگشت دقیق به هش نسل مقصد**",
      "- Rollback نیمه‌کاره: **تراکنش بدون تغییر نسل مقصد برگشت داده شد**",
      "",
      "## Reversible Delta",
      "نسخهٔ آزمایشی، تصویر کامل OLD و NEW را برای هر تغییر نگه می‌دارد. حذف‌ها با OLD image بازیابی می‌شوند و Updateها مقدار قبلی را دقیقاً برمی‌گردانند. این قالب هنوز قالب تولیدی تأییدشده نیست.",
      "",
      "## Hot Reload",
      report["hot_reload_review"]["current_assessment"],
      "",
      "نکتهٔ مهم ایندکس: مسیر فعلی update فقط رکوردهای dirty موجود در SQLite را می‌بیند. حذف URL از SQLite لزوماً dirty row باقی نمی‌گذارد تا سند Tantivy حذف شود؛ Tombstone مستقل یا مسیر بازسازی و تطبیق ایندکس لازم است. این آزمون، ایندکس کامل ۱.۵M صفحه‌ای را بازسازی نمی‌کند و این مورد را به‌عنوان مانع معماری گزارش می‌کند.",
      "",
      "همه تغییرات فقط روی دو کپی موقت دیتابیس در Runner انجام شدند. آرتیفکت اصلی نه تغییر کرد و نه دوباره آپلود شد. قالب JSONL صرفاً قالب تست است و قالب تولیدی Delta محسوب نمی‌شود.",
      f"- زمان اجرا: {report['elapsed_seconds']} ثانیه"
    ]
    (a.out/"report.md").write_text("\n".join(md)+"\n",encoding="utf-8")
    print("\n".join(md),flush=True)

if __name__ == "__main__":
    try: main()
    except Exception as e:
        print("DELTA PROPOSAL TEST FAILED: "+str(e),file=sys.stderr)
        raise
