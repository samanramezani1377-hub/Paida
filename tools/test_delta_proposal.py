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
    source = sqlite3.connect(source_path.resolve().as_uri()+"?mode=ro", uri=True, timeout=60)
    source.execute("PRAGMA query_only=ON")
    report = {"source_artifact_read_only":True, "production_data_modified":False,
              "source_db_bytes":source_path.stat().st_size}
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
                report["controlled_test_changes"] = mutate(target)
                base_hash, _ = digest(base); target_hash, _ = digest(target)
                report["base_logical_sha256"], report["target_logical_sha256"] = base_hash, target_hash
                if base_hash == target_hash: raise RuntimeError("Test mutations did not change target")
                delta = Path(tmp)/"delta.jsonl"
                counts = create_delta(base,target,delta)
                report["delta"] = {**counts,"bytes":delta.stat().st_size,
                                   "note":"JSONL is test harness format, not approved production format"}
                interrupted = apply_delta(base,delta,rollback_after=1)
                rolled_hash, _ = digest(base)
                if rolled_hash != base_hash: raise RuntimeError("Interrupted transaction changed baseline")
                report["interrupted_transaction_rollback"] = {"operations_attempted":interrupted,"baseline_preserved":True}
                applied = apply_delta(base,delta)
                applied_hash, counts_after = digest(base)
                if applied_hash != target_hash: raise RuntimeError("Delta round-trip digest mismatch")
                fk = base.execute("PRAGMA foreign_key_check").fetchall()
                if fk: raise RuntimeError(f"Foreign key violations after apply: {len(fk)}")
                replayed = apply_delta(base,delta)
                replay_hash, _ = digest(base)
                if replay_hash != target_hash: raise RuntimeError("Committed Delta replay was not idempotent")
                report["apply"] = {"operations":applied,"digest_matches_target":True,"foreign_key_violations":0}
                report["replay"] = {"operations":replayed,"digest_unchanged":True}
                report["table_counts_after_apply"] = counts_after
            finally:
                base.close(); target.close()
    finally:
        source.close()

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
