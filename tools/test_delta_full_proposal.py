#!/usr/bin/env python3
"""Five-stage, real-artifact Delta evaluation. All writes stay in disposable copies."""
import argparse, json, os, shutil, signal, sqlite3, subprocess, tempfile, time, urllib.parse, urllib.request
from pathlib import Path

def run(cmd, *, cwd=None, timeout=1800, check=True, log_path=None):
    if log_path is None:
        p = subprocess.run(cmd, cwd=cwd, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
    else:
        import queue, threading
        chunks = []
        output_queue = queue.Queue()
        started = time.monotonic()
        log_path = Path(log_path)
        log_path.parent.mkdir(parents=True, exist_ok=True)
        with log_path.open("w", encoding="utf-8", buffering=1) as log:
            proc = subprocess.Popen(cmd, cwd=cwd, text=True, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, bufsize=1)
            def pump_output():
                for line in proc.stdout:
                    output_queue.put(line)
                output_queue.put(None)
            reader = threading.Thread(target=pump_output, daemon=True)
            reader.start()
            finished = False
            while not finished:
                try:
                    line = output_queue.get(timeout=30)
                except queue.Empty:
                    elapsed = int(time.monotonic() - started)
                    if timeout is not None and elapsed >= timeout:
                        proc.terminate()
                        try:
                            proc.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait(timeout=10)
                        raise subprocess.TimeoutExpired(cmd, timeout, output="".join(chunks))
                    heartbeat = f"[PAIDA-TEST] subprocess still running; elapsed={elapsed}s; timeout={timeout}s; log={log_path}; bytes={log_path.stat().st_size if log_path.exists() else 0}\n"
                    print(heartbeat, end="", flush=True)
                    log.write(heartbeat)
                    continue
                if line is None:
                    finished = True
                    continue
                chunks.append(line)
                print(line, end="", flush=True)
                log.write(line)
            returncode = proc.wait()
        p = subprocess.CompletedProcess(cmd, returncode, stdout="".join(chunks), stderr=None)
    if check and p.returncode:
        raise RuntimeError(f"command failed ({p.returncode}): {' '.join(map(str, cmd))}\n{p.stdout[-12000:]}")
    return p

def save_checkpoint(out_dir, report, started, phase):
    snapshot = dict(report)
    snapshot["checkpoint"] = phase
    snapshot["overall"] = "IN_PROGRESS"
    snapshot["elapsed_seconds"] = round(time.time() - started, 2)
    path = Path(out_dir) / "progress-report.json"
    path.write_text(json.dumps(snapshot, ensure_ascii=False, indent=2, default=str) + "\n", encoding="utf-8")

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
    report["crawler_test_configuration"] = {
        "max_pages": 2000, "max_depth": 1, "concurrency": 128,
        "requests": 10000, "max_minutes": 45, "delay_ms": 250,
        "max_disk_gb": 90, "timeout_seconds": 2700
    }
    save_checkpoint(a.out, report, started, "initialized")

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
    save_checkpoint(a.out, report, started, "stages_1_2_passed")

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
        update_index(index_updater, clone)
        docs_after_soft_delete = index_doc_count(index_probe, clone)
        after_remove = search(binary, clone, marker)
        if any(h.get("url") == url for h in after_remove): raise RuntimeError("soft-delete tombstone remained visible after Tantivy update")
        if docs_after_soft_delete != docs_after_update - 1:
            raise RuntimeError(f"soft-delete should remove exactly one Tantivy document, counts {docs_after_update}->{docs_after_soft_delete}")

        hard_url, hard_title = choose_page(db_a, exclude=url)
        c = sqlite3.connect(db_a)
        try:
            c.execute("""CREATE TABLE IF NOT EXISTS index_tombstones(
                url TEXT PRIMARY KEY, created_at INTEGER NOT NULL)""")
            c.execute("INSERT INTO index_tombstones(url, created_at) VALUES(?, ?)", (hard_url, int(time.time())))
            c.execute("DELETE FROM urls WHERE url=?", (hard_url,))
            c.commit()
        finally: c.close()
        docs_before_hard_delete_update = index_doc_count(index_probe, clone)
        update_index(index_updater, clone)
        docs_after_hard_delete_update = index_doc_count(index_probe, clone)
        if docs_after_hard_delete_update != docs_before_hard_delete_update - 1:
            raise RuntimeError("durable physical-delete tombstone did not remove exactly one Tantivy document")
        report["stages"]["3_tantivy_sync"] = {
            "status": "PASS", "real_page_update_visible": True,
            "document_count_before_update": docs_before_update, "document_count_after_update": docs_after_update,
            "document_count_after_soft_delete": docs_after_soft_delete,
            "crawler_style_soft_delete_removed_from_search_and_index": True,
            "hard_deleted_url": hard_url, "document_count_after_hard_delete": docs_after_hard_delete_update,
            "physical_delete_tombstone_removed_from_index": True,
            "detail": "Verified on a copied real index: the durable SQLite tombstone survives physical row deletion and removes the orphan Tantivy document without a full-corpus rebuild."}
        save_checkpoint(a.out, report, started, "stage_3_tantivy_passed")

        hot_url, hot_title = choose_page(db_a, exclude=(url, hard_url))
        old_marker, new_marker = "deltaoldgenerationprobe", "deltanewgenerationprobe"
        c = sqlite3.connect(db_a)
        try:
            c.execute("UPDATE urls SET title=?, dirty=1 WHERE url=?", (hot_title + " " + old_marker, hot_url)); c.commit()
        finally: c.close()
        update_index(index_updater, clone)
        old_hits = search(binary, clone, old_marker)
        if not any(h.get("url") == hot_url for h in old_hits): raise RuntimeError("could not prepare old-generation Tantivy marker")

        generation_b = tmp / "generation-b"; generation_b.mkdir(); bdb = generation_b / "paida.db"
        shutil.copytree(clone / "index3", generation_b / "index3")
        shutil.copy2(clone / "index3.built", generation_b / "index3.built")
        src = sqlite3.connect(f"file:{db_a.resolve()}?mode=ro", uri=True); dst = sqlite3.connect(bdb)
        try: src.backup(dst, pages=4096, sleep=.01)
        finally: dst.close(); src.close()
        c = sqlite3.connect(bdb)
        try:
            c.execute("UPDATE urls SET title=?, dirty=1 WHERE url=?", (hot_title + " " + new_marker, hot_url)); c.commit()
        finally: c.close()
        # The production switch restarts the process after changing search-current.
        # Build the matching Tantivy generation before testing that restart.
        update_index(index_updater, generation_b)

        active = tmp / "active"; active.symlink_to(clone, target_is_directory=True); port = 18761
        proc = None
        def start_server():
            child = subprocess.Popen([str(server), str(active), f"127.0.0.1:{port}"],
                                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            for _ in range(90):
                if child.poll() is not None:
                    raise RuntimeError("isolated API server exited before health check")
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=2) as response:
                        if json.loads(response.read().decode()).get("ok") is True:
                            return child
                except Exception:
                    time.sleep(1)
            child.terminate()
            try: child.wait(timeout=10)
            except subprocess.TimeoutExpired: child.kill(); child.wait(timeout=10)
            raise RuntimeError("isolated API server did not become healthy")
        try:
            proc = start_server()
            next_link = tmp / "active.next"; next_link.symlink_to(generation_b, target_is_directory=True); os.replace(next_link, active)

            # Simulate the real deployment sequence: stop the old process after
            # the atomic symlink replacement, then start a fresh process. This
            # also models recovery after a crash between link replacement/start.
            proc.send_signal(signal.SIGTERM)
            try: proc.wait(timeout=15)
            except subprocess.TimeoutExpired: proc.kill(); proc.wait(timeout=10)
            proc = start_server()

            new_hits = api_search(port, new_marker)
            new_hit = next((h for h in new_hits if h.get("url") == hot_url), None)
            old_hits_after_restart = api_search(port, old_marker)
            old_hit = next((h for h in old_hits_after_restart if h.get("url") == hot_url), None)
            if not new_hit or old_hit:
                raise RuntimeError("fresh API process did not load the matching SQLite and Tantivy generation after restart")
            report["stages"]["4_live_generation_switch"] = {
                "status": "PASS", "hot_reload_safe": False, "controlled_restart_safe": True,
                "new_generation_visible": True, "old_generation_not_visible": True,
                "old_index_query": old_marker, "new_index_query": new_marker,
                "detail": "After an atomic data-link replacement and process restart, the fresh API loaded the matching SQLite and Tantivy generation. The old process was stopped before the new process served requests; no mixed-generation response was observed."}
            save_checkpoint(a.out, report, started, "stage_4_controlled_restart_passed")
        finally:
            if proc is not None and proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                try: proc.wait(timeout=15)
                except subprocess.TimeoutExpired: proc.kill(); proc.wait(timeout=10)

    with tempfile.TemporaryDirectory(prefix="paida-delta-crawl-") as tmp:
        crawl_copy = Path(tmp) / "crawl-live-copy"; clone_tree(source, crawl_copy); crawl_db = find_db(crawl_copy)
        crawl_limit = 2000
        old_page_target = 1000
        c = sqlite3.connect(f"file:{crawl_db.resolve()}?mode=ro", uri=True)
        try:
            old_targets = c.execute("""SELECT u.url,u.host FROM urls u
                WHERE u.text_z IS NOT NULL AND u.title IS NOT NULL
                  AND length(trim(u.title))>0 AND u.hash IS NOT NULL
                  AND u.fetched_at IS NOT NULL
                  AND EXISTS (SELECT 1 FROM hosts h WHERE h.host=u.host AND h.seed=1)
                  AND u.host LIKE '%.ir'
                ORDER BY u.host,u.url LIMIT ?""", (old_page_target,)).fetchall()
        finally: c.close()
        old_urls = [row[0] for row in old_targets]
        old_hosts = sorted({row[1] for row in old_targets})
        if len(old_urls) != old_page_target:
            raise RuntimeError(
                f"real crawler test requires {old_page_target} eligible previously fetched .ir seed pages; found {len(old_urls)}"
            )
        c = sqlite3.connect(crawl_db)
        try:
            # Snapshot URL identities inside the disposable copy so pages created
            # during this run can be distinguished from URLs already in the artifact.
            c.execute("CREATE TABLE __delta_test_initial_urls(url TEXT PRIMARY KEY)")
            c.execute("INSERT INTO __delta_test_initial_urls(url) SELECT url FROM urls")
            # Freeze every pre-existing URL, then make exactly 1,000 previously
            # fetched pages due for refresh. Age their fetched_at only in this copy.
            c.execute("UPDATE urls SET next_fetch=4102444800")
            c.executemany(
                "UPDATE urls SET next_fetch=0, fetched_at=1, failures=0, error=NULL WHERE url=?",
                [(url,) for url in old_urls],
            )
            # Force sitemap discovery only for the selected seed hosts. This lets
            # the real crawler add previously unseen pages without flooding the run
            # with sitemap work from every seed in the full corpus.
            c.execute("""INSERT OR REPLACE INTO sitemap_runs(host,next_fetch)
                         SELECT host,4102444800 FROM hosts WHERE seed=1""")
            c.executemany(
                "INSERT OR REPLACE INTO sitemap_runs(host,next_fetch) VALUES(?,0)",
                [(host,) for host in old_hosts],
            )
            c.commit()
            due_count = c.execute("SELECT COUNT(*) FROM urls WHERE next_fetch<=unixepoch()").fetchone()[0]
            sitemap_due_count = c.execute(
                "SELECT COUNT(*) FROM hosts h JOIN sitemap_runs s ON s.host=h.host "
                "WHERE h.seed=1 AND s.next_fetch<=unixepoch()"
            ).fetchone()[0]
            if due_count != old_page_target:
                raise RuntimeError(f"expected exactly {old_page_target} pre-existing due URLs, found {due_count}")
            if sitemap_due_count != len(old_hosts):
                raise RuntimeError(f"expected {len(old_hosts)} selected seed sitemaps due, found {sitemap_due_count}")
        finally: c.close()
        before = sqlite3.connect(f"file:{crawl_db.resolve()}?mode=ro", uri=True)
        try: before_count = before.execute("SELECT COUNT(*) FROM urls").fetchone()[0]
        finally: before.close()
        crawl_result = run([str(binary), "--data", str(crawl_copy), "crawl",
                            "--max-pages", str(crawl_limit), "--max-depth", "1", "--concurrency", "128",
                            "--requests", "10000", "--max-minutes", "45", "--delay-ms", "250",
                            "--max-disk-gb", "90"], timeout=2700,
                           log_path=a.out / "crawler.log")
        after = sqlite3.connect(crawl_db)
        try:
            after_count = after.execute("SELECT COUNT(*) FROM urls").fetchone()[0]
            new_urls_added = after.execute(
                "SELECT COUNT(*) FROM urls u LEFT JOIN __delta_test_initial_urls i ON i.url=u.url "
                "WHERE i.url IS NULL"
            ).fetchone()[0]
            new_urls_fetched = after.execute(
                "SELECT COUNT(*) FROM urls u LEFT JOIN __delta_test_initial_urls i ON i.url=u.url "
                "WHERE i.url IS NULL AND u.fetched_at IS NOT NULL AND u.text_z IS NOT NULL AND u.hash IS NOT NULL"
            ).fetchone()[0]
            old_rows_after = after.execute(
                "SELECT COUNT(*) FROM urls WHERE url IN (" + ",".join("?" for _ in old_urls) +
                ") AND fetched_at>1 AND text_z IS NOT NULL AND hash IS NOT NULL",
                old_urls,
            ).fetchone()[0]
            after.execute("DROP TABLE __delta_test_initial_urls")
            after.commit()
        finally: after.close()
        import re
        m = re.search(r"attempted\s+(\d+)\s+URLs", crawl_result.stdout)
        attempted = int(m.group(1)) if m else None
        metrics = re.search(
            r"page URL attempts: revisits=(\d+).*new-pages=(\d+).*new-domains=(\d+)",
            crawl_result.stdout,
        )
        if not metrics:
            raise RuntimeError("crawler did not emit its revisit/new-page allocation metrics")
        revisits, new_pages, new_domains = map(int, metrics.groups())
        if attempted != crawl_limit:
            raise RuntimeError(f"isolated crawler should attempt exactly {crawl_limit} URLs, attempted={attempted}")
        if revisits + new_pages + new_domains != attempted:
            raise RuntimeError(
                f"crawler allocation metrics do not reconcile: revisits={revisits}, "
                f"new_pages={new_pages}, new_domains={new_domains}, attempted={attempted}"
            )
        if revisits < 100 or new_pages < 100:
            raise RuntimeError(
                f"mixed crawl coverage too low: revisits={revisits}, newly discovered page attempts={new_pages}"
            )
        if old_rows_after == 0:
            raise RuntimeError("no previously stored page was successfully refreshed")
        if new_urls_added == 0 or new_urls_fetched == 0:
            raise RuntimeError(
                f"no successfully stored newly discovered pages: added={new_urls_added}, fetched={new_urls_fetched}"
            )
        report["stages"]["5_real_crawler"] = {
            "status": "PASS",
            "concurrency": 128, "requests_limit": 10000, "max_minutes": 45,
            "delay_ms": 250, "process_timeout_seconds": 2700,
            "total_page_attempt_limit": crawl_limit,
            "attempted_urls": attempted,
            "old_pages_marked_for_refresh": old_page_target,
            "selected_seed_hosts_for_sitemap_discovery": len(old_hosts),
            "sitemaps_for_selected_hosts_due": sitemap_due_count,
            "attempted_old_page_revisits": revisits,
            "attempted_new_pages": new_pages,
            "attempted_new_domains": new_domains,
            "successfully_refreshed_old_pages": old_rows_after,
            "new_urls_added_during_test": new_urls_added,
            "new_urls_successfully_fetched_during_test": new_urls_fetched,
            "urls_count_before": before_count,
            "urls_count_after": after_count,
            "detail": "Production crawler ran up to 2,000 total page URL attempts on a separate writable full copy. It refreshed previously fetched real .ir seed pages and discovered/fetched previously unseen URLs from selected real seed-host sitemaps/links. All original artifact data remained read-only.",
            "crawler_output_tail": crawl_result.stdout[-10000:]}
        save_checkpoint(a.out, report, started, "stage_5_crawler_passed")

    source_after = snapshot_tree(source); unchanged = source_snapshot == source_after
    report["source_immutability"] = {"status": "PASS" if unchanged else "FAIL",
                                     "files_before": len(source_snapshot), "files_after": len(source_after),
                                     "metadata_identical": unchanged}
    if not unchanged: raise RuntimeError("source artifact metadata changed during test")
    report["elapsed_seconds"] = round(time.time()-started, 2)
    report["overall"] = "PASS"
    report["decision"] = ("All five isolated stages passed on disposable copies of the selected real-data artifact. "
        "SQLite change capture and reversible all-table Delta round-trip were verified; durable Tantivy updates "
        "and tombstones were verified; generation switching was verified only with a controlled process restart; "
        "and the production crawler completed a bounded mixed refresh/discovery run. The source artifact remained unchanged. "
        "This validates the tested code path but does not replace a first controlled VPS migration and rollback rehearsal.")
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
