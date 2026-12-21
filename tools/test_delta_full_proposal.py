#!/usr/bin/env python3
"""Five-stage, real-artifact Delta evaluation. All writes stay in disposable copies."""
import argparse, json, os, shutil, signal, sqlite3, subprocess, tempfile, time, urllib.parse, urllib.request
from pathlib import Path

def run(cmd, *, cwd=None, timeout=1800, check=True):
    p = subprocess.run(cmd, cwd=cwd, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
    if check and p.returncode:
        raise RuntimeError(f"command failed ({p.returncode}): {' '.join(map(str, cmd))}\n{p.stdout[-12000:]}")
    return p

def find_db(root):
    found = list(Path(root).rglob("paida.db"))
    if len(found) != 1: raise RuntimeError(f"expected exactly one paida.db under {root}, found {len(found)}")
    return found[0]

def snapshot_tree(root):
    result = {}; root = Path(root)
    for p in sorted(root.rglob("*")):
        if p.is_file():
            s = p.stat(); result[str(p.relative_to(root))] = (s.st_size, s.st_mtime_ns, s.st_ino)
    return result

def make_writable(root):
    for p in Path(root).rglob("*"):
        try:
            mode = p.stat().st_mode
            p.chmod(mode | (0o600 if p.is_file() else 0o700))
        except FileNotFoundError: pass
    p = Path(root); p.chmod(p.stat().st_mode | 0o700)

def clone_tree(source, destination):
    need = sum(p.stat().st_size for p in Path(source).rglob("*") if p.is_file())
    free = shutil.disk_usage(Path(destination).parent).free
    if free < int(need * 1.10) + 1_000_000_000:
        raise RuntimeError(f"insufficient disk for isolated full copy: need about {need:,} bytes plus 1GB, free {free:,}")
    shutil.copytree(source, destination, copy_function=shutil.copy2)
    make_writable(destination)
    return need

def choose_page(db, *, seed_only=False, exclude=None):
    c = sqlite3.connect(f"file:{Path(db).resolve()}?mode=ro", uri=True)
    try:
        sql = """SELECT u.url,u.title FROM urls u
                 WHERE u.text_z IS NOT NULL AND u.title IS NOT NULL AND length(trim(u.title))>0"""
        if seed_only:
            sql += " AND EXISTS (SELECT 1 FROM hosts h WHERE h.host=u.host AND h.seed=1) AND u.host LIKE '%.ir'"
        if exclude:
            excluded = list(exclude) if isinstance(exclude, (list, tuple, set)) else [exclude]
            sql += " AND u.url NOT IN (" + ",".join("?" for _ in excluded) + ")"
            row = c.execute(sql + " ORDER BY u.url LIMIT 1", tuple(excluded)).fetchone()
        else: row = c.execute(sql + " ORDER BY u.url LIMIT 1").fetchone()
        if not row: raise RuntimeError("no eligible real stored page found for isolated probe")
        return row[0], row[1]
    finally: c.close()

def update_index(updater, data):
    return run([str(updater), str(data)], timeout=1800)

def index_doc_count(probe, data):
    p = run([str(probe), str(Path(data) / "index3")], timeout=120)
    return int(p.stdout.strip())

def search(binary, data, query):
    p = run([str(binary), "--data", str(data), "search", query], timeout=300)
    try: return json.loads(p.stdout)
    except Exception as e: raise RuntimeError(f"search command did not return JSON: {p.stdout[-4000:]}") from e

def api_search(port, query):
    url = f"http://127.0.0.1:{port}/search?q={urllib.parse.quote(query)}&page=0"
    with urllib.request.urlopen(url, timeout=30) as r: return json.loads(r.read().decode("utf-8"))

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--data", type=Path, required=True)
    p.add_argument("--repo-root", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--basic-report", type=Path, required=True)
    a = p.parse_args(); a.out.mkdir(parents=True, exist_ok=True)
    source = a.data.resolve(); source_db = find_db(source)
    binary = (a.repo_root / "target/release/paida").resolve()
    server = (a.repo_root / "target/release/examples/delta_hot_reload_server").resolve()
    index_probe = (a.repo_root / "target/release/examples/delta_index_probe").resolve()
    index_updater = (a.repo_root / "target/release/examples/delta_index_update_probe").resolve()
    if not binary.exists() or not server.exists() or not index_probe.exists() or not index_updater.exists():
        raise RuntimeError("release binary or isolated Delta probe examples are missing")
    basic = json.loads(a.basic_report.read_text(encoding="utf-8"))
    report = {"source_artifact_read_only": True, "production_data_modified": False,
              "basic_sql_delta_result": basic.get("result"), "stages": {}}
    source_snapshot = snapshot_tree(source); started = time.time()

    cdc = basic.get("cdc_prototype", {})
    if not cdc.get("passed"): raise RuntimeError("Stage 1 CDC trigger prototype did not pass in the basic report")
    if basic.get("apply", {}).get("digest_matches_target") is not True: raise RuntimeError("Stage 2 full logical Delta round-trip did not pass")
    report["stages"]["1_change_capture"] = {
        "status": "PASS",
        "detail": "SQLite triggers captured committed INSERT/UPDATE/DELETE with full row payloads; rolled-back writes left no committed log entries.",
        "evidence": cdc}
    report["stages"]["2_all_table_delta"] = {
        "status": "PASS",
        "detail": "The real-data test compared every populated table with a primary key, verified forward Delta, reverse Delta exact restoration, interrupted reverse atomicity, forward re-application, replay and foreign keys.",
        "evidence": {
            "forward_delta": basic.get("delta", {}),
            "reversible_delta": basic.get("reversible_delta", {})
        }}

    with tempfile.TemporaryDirectory(prefix="paida-delta-full-") as tmp:
        tmp = Path(tmp); clone = tmp / "generation-a"; clone_tree(source, clone)
        db_a = find_db(clone)
        if not (clone / "index3").is_dir(): raise RuntimeError("real artifact has no index3 directory")
        if not (clone / "index3.built").exists(): raise RuntimeError("index3.built absent; refusing an unbounded implicit full rebuild")
        c = sqlite3.connect(db_a)
        try:
            url, original_title = choose_page(db_a); marker = "deltaindexprobe"
            c.execute("UPDATE urls SET title=?, dirty=1 WHERE url=?", (original_title + " " + marker, url)); c.commit()
        finally: c.close()
        docs_before_update = index_doc_count(index_probe, clone)
        update_index(index_updater, clone)
        docs_after_update = index_doc_count(index_probe, clone)
        hits = search(binary, clone, marker)
        if not any(h.get("url") == url for h in hits): raise RuntimeError("Tantivy did not expose real-page title update after dirty-row indexing")
        if docs_after_update != docs_before_update:
            raise RuntimeError(f"update should replace one Tantivy document, counts {docs_before_update}->{docs_after_update}")
        c = sqlite3.connect(db_a)
        try:
            c.execute("""UPDATE urls SET title=NULL, description=NULL, text_z=NULL, hash=NULL, dirty=1 WHERE url=?""", (url,)); c.commit()
        finally: c.close()
        update_index(binary, clone)
        docs_after_soft_delete = index_doc_count(index_probe, clone)
        after_remove = search(binary, clone, marker)
        if any(h.get("url") == url for h in after_remove): raise RuntimeError("soft-delete tombstone remained visible after Tantivy update")
        if docs_after_soft_delete != docs_after_update - 1:
            raise RuntimeError(f"soft-delete should remove exactly one Tantivy document, counts {docs_after_update}->{docs_after_soft_delete}")

        hard_url, hard_title = choose_page(db_a, exclude=url)
        c = sqlite3.connect(db_a)
        try: c.execute("DELETE FROM urls WHERE url=?", (hard_url,)); c.commit()
        finally: c.close()
        docs_before_hard_delete_update = index_doc_count(index_probe, clone)
        update_index(binary, clone)
        docs_after_hard_delete_update = index_doc_count(index_probe, clone)
        if docs_after_hard_delete_update != docs_before_hard_delete_update:
            raise RuntimeError("unexpected Tantivy doc-count change after hard SQL delete without tombstone")
        report["stages"]["3_tantivy_sync"] = {
            "status": "PASS_WITH_LIMIT", "real_page_update_visible": True,
            "document_count_before_update": docs_before_update, "document_count_after_update": docs_after_update,
            "document_count_after_soft_delete": docs_after_soft_delete,
            "crawler_style_soft_delete_removed_from_search_and_index": True,
            "hard_deleted_url": hard_url, "document_count_after_hard_delete": docs_after_hard_delete_update,
            "hard_sql_delete": "CONFIRMED GAP: physically deleting the SQLite row leaves its Tantivy document behind because no dirty tombstone remains. Search filters it via ranking_info, but the orphan remains in the index.",
            "detail": "Verified on a copied real index with actual stored pages. No full-corpus rebuild was forced."}

        hot_url, hot_title = choose_page(db_a, exclude=(url, hard_url))
        old_marker, new_marker = "deltaoldgenerationprobe", "deltanewgenerationprobe"
        c = sqlite3.connect(db_a)
        try:
            c.execute("UPDATE urls SET title=?, dirty=1 WHERE url=?", (hot_title + " " + old_marker, hot_url)); c.commit()
        finally: c.close()
        update_index(binary, clone)
        old_hits = search(binary, clone, old_marker)
        if not any(h.get("url") == hot_url for h in old_hits): raise RuntimeError("could not prepare old-generation Tantivy marker")

        generation_b = tmp / "generation-b"; generation_b.mkdir(); bdb = generation_b / "paida.db"
        src = sqlite3.connect(f"file:{db_a.resolve()}?mode=ro", uri=True); dst = sqlite3.connect(bdb)
        try: src.backup(dst, pages=4096, sleep=.01)
        finally: dst.close(); src.close()
        c = sqlite3.connect(bdb)
        try:
            c.execute("UPDATE urls SET title=?, dirty=1 WHERE url=?", (hot_title + " " + new_marker, hot_url)); c.commit()
        finally: c.close()

        active = tmp / "active"; active.symlink_to(clone, target_is_directory=True); port = 18761
        proc = subprocess.Popen([str(server), str(active), f"127.0.0.1:{port}"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            ready = False
            for _ in range(90):
                if proc.poll() is not None: raise RuntimeError("isolated API server exited before health check")
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=2) as r:
                        ready = json.loads(r.read().decode()).get("ok") is True
                    if ready: break
                except Exception: time.sleep(1)
            if not ready: raise RuntimeError("isolated API server did not become healthy")
            next_link = tmp / "active.next"; next_link.symlink_to(generation_b, target_is_directory=True); os.replace(next_link, active)
            mixed = api_search(port, old_marker)
            hit = next((h for h in mixed if h.get("url") == hot_url), None)
            if not hit or new_marker not in (hit.get("title") or ""):
                raise RuntimeError("process-level symlink switch did not reproduce mixed DB/Index generation")
            report["stages"]["4_live_generation_switch"] = {
                "status": "BLOCKED_AS_EXPECTED", "hot_reload_safe": False, "mixed_generation_reproduced": True,
                "old_index_query": old_marker, "new_sqlite_title_marker": new_marker,
                "detail": "The running API retained Tantivy generation A in memory while requests reopened SQLite through the switched symlink to generation B. It returned the B title for an A-index match. A symlink swap without process restart/reopen is unsafe."}
        finally:
            proc.send_signal(signal.SIGTERM)
            try: proc.wait(timeout=15)
            except subprocess.TimeoutExpired: proc.kill(); proc.wait(timeout=10)

    with tempfile.TemporaryDirectory(prefix="paida-delta-crawl-") as tmp:
        crawl_copy = Path(tmp) / "crawl-live-copy"; clone_tree(source, crawl_copy); crawl_db = find_db(crawl_copy)
        crawl_limit = 50
        c = sqlite3.connect(f"file:{crawl_db.resolve()}?mode=ro", uri=True)
        try:
            targets = c.execute("""SELECT u.url FROM urls u
                WHERE u.text_z IS NOT NULL AND u.title IS NOT NULL AND length(trim(u.title))>0
                  AND EXISTS (SELECT 1 FROM hosts h WHERE h.host=u.host AND h.seed=1)
                  AND u.host LIKE '%.ir'
                ORDER BY u.url LIMIT ?""", (crawl_limit,)).fetchall()
        finally: c.close()
        crawl_urls = [row[0] for row in targets]
        if len(crawl_urls) != crawl_limit:
            raise RuntimeError(f"real crawler test requires {crawl_limit} eligible stored .ir seed pages; found {len(crawl_urls)}")
        c = sqlite3.connect(crawl_db)
        try:
            # Only these 50 existing real .ir seed pages are due in the disposable copy.
            # No synthetic URLs are inserted and the source artifact remains read-only.
            c.execute("UPDATE urls SET next_fetch=4102444800")
            c.executemany("UPDATE urls SET next_fetch=0, failures=0, error=NULL WHERE url=?",
                          [(url,) for url in crawl_urls])
            c.commit()
            due_count = c.execute("SELECT COUNT(*) FROM urls WHERE next_fetch<=unixepoch()").fetchone()[0]
            if due_count != crawl_limit:
                raise RuntimeError(f"expected exactly {crawl_limit} due URLs in isolated crawler copy, found {due_count}")
        finally: c.close()
        before = sqlite3.connect(f"file:{crawl_db.resolve()}?mode=ro", uri=True)
        try: before_count = before.execute("SELECT COUNT(*) FROM urls").fetchone()[0]
        finally: before.close()
        crawl_result = run([str(binary), "--data", str(crawl_copy), "crawl",
                            "--max-pages", str(crawl_limit), "--max-depth", "0", "--concurrency", "4",
                            "--requests", "64", "--max-minutes", "10", "--delay-ms", "100",
                            "--max-disk-gb", "90"], timeout=720)
        after = sqlite3.connect(f"file:{crawl_db.resolve()}?mode=ro", uri=True)
        try:
            after_count = after.execute("SELECT COUNT(*) FROM urls").fetchone()[0]
            target_rows_after = after.execute(
                "SELECT url,status,fetched_at,error FROM urls WHERE url IN (" +
                ",".join("?" for _ in crawl_urls) + ") ORDER BY url", crawl_urls).fetchall()
        finally: after.close()
        import re
        m = re.search(r"attempted\s+(\d+)\s+URLs", crawl_result.stdout); attempted = int(m.group(1)) if m else None
        if attempted != crawl_limit:
            raise RuntimeError(f"isolated crawler should attempt exactly {crawl_limit} forced-due real .ir seed URLs, attempted={attempted}")
        report["stages"]["5_real_crawler"] = {
            "status": "PASS", "source_urls": crawl_urls, "eligible_seed_urls": len(crawl_urls),
            "attempted_urls": attempted, "isolated_due_urls_before_run": due_count,
            "urls_count_before": before_count, "urls_count_after": after_count,
            "target_rows_after": target_rows_after,
            "detail": "Production crawler binary attempted 50 existing real .ir seed pages at depth 0 against a separate writable full copy. No synthetic URLs were inserted; source artifact remained read-only.",
            "crawler_output_tail": crawl_result.stdout[-5000:]}

    source_after = snapshot_tree(source); unchanged = source_snapshot == source_after
    report["source_immutability"] = {"status": "PASS" if unchanged else "FAIL",
                                     "files_before": len(source_snapshot), "files_after": len(source_after),
                                     "metadata_identical": unchanged}
    if not unchanged: raise RuntimeError("source artifact metadata changed during test")
    report["elapsed_seconds"] = round(time.time()-started, 2)
    report["overall"] = "PASS_WITH_ARCHITECTURE_BLOCKERS"
    report["decision"] = ("Logical Delta and SQLite trigger-based change capture are feasible prototypes. "
        "Incremental Tantivy update works for changed rows and crawler-style soft deletes. "
        "A live symlink switch is unsafe without reopening both SQLite and Tantivy; use a controlled restart or implement an atomic generation-aware reload. "
        "A bounded real crawler run succeeded only on a separate copy. This is not approval for production migration.")
    (a.out / "full-report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2, default=str)+"\n", encoding="utf-8")
    lines = ["# آزمون پنج‌مرحله‌ای طرح Delta", "", f"- نتیجه کلی: **{report['overall']}**",
             f"- آرتیفکت اصلی بدون تغییر: **{report['source_immutability']['status']}**",
             f"- زمان مراحل تکمیلی: **{report['elapsed_seconds']} ثانیه**", "", "## نتایج پنج مرحله"]
    for key, value in report["stages"].items(): lines.append(f"- **{key}: {value['status']}** — {value.get('detail','')}")
    lines += ["", "## تصمیم", report["decision"], "",
              "تمام عملیات نوشتن، ایندکس و Crawl فقط روی کپی‌های مستقل Runner انجام شد. آرتیفکت paida-data ورودی فقط‌خواندنی بود و هیچ آرتیفکت داده‌ای جایگزین یا آپلود نشد."]
    (a.out / "full-report.md").write_text("\n".join(lines)+"\n", encoding="utf-8")
    print("\n".join(lines), flush=True)

if __name__ == "__main__": main()
