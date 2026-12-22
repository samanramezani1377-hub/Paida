#!/usr/bin/env python3
"""Production Delta package builder/applier for Paida's two-generation VPS layout."""
import argparse
import hashlib
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid
import zipfile
from pathlib import Path

from test_delta_proposal import create_delta_packages, apply_reversible_delta, digest

def connect(path, readonly=False):
    if readonly:
        db = sqlite3.connect(f"file:{Path(path).resolve()}?mode=ro", uri=True, timeout=60)
        db.execute("PRAGMA query_only=ON")
    else:
        db = sqlite3.connect(path, timeout=60)
        db.execute("PRAGMA busy_timeout=60000")
    return db

def generation(db):
    try:
        row = db.execute("SELECT value FROM paida_meta WHERE key='generation'").fetchone()
        return row[0] if row else None
    except sqlite3.OperationalError:
        return None

def set_generation(db, value):
    db.execute("CREATE TABLE IF NOT EXISTS paida_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)")
    db.execute("INSERT INTO paida_meta(key,value) VALUES('generation',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (value,))
    db.commit()

def validate(data):
    data = Path(data)
    db_path = data / "paida.db"
    if not db_path.is_file():
        raise RuntimeError(f"missing SQLite database: {db_path}")
    db = connect(db_path, True)
    try:
        check = db.execute("PRAGMA integrity_check").fetchone()[0]
        if check != "ok":
            raise RuntimeError(f"SQLite integrity_check: {check}")
        fk = db.execute("PRAGMA foreign_key_check").fetchall()
        if fk:
            raise RuntimeError(f"foreign_key_check: {len(fk)} violations")
        gen = generation(db)
    finally:
        db.close()
    if not (data / "index3").is_dir() or not (data / "index3.built").is_file():
        raise RuntimeError("Tantivy index3 or index3.built missing")
    return {"generation": gen, "sqlite_integrity": check, "foreign_key_violations": 0}

def build(base_dir, target_dir, output):
    base_dir, target_dir, output = map(Path, (base_dir, target_dir, output))
    base = connect(base_dir / "paida.db", True)
    target = connect(target_dir / "paida.db", True)
    try:
        bg, tg = generation(base), generation(target)
        if not bg or not tg or bg == tg:
            raise RuntimeError(f"invalid generation pair: base={bg!r}, target={tg!r}")
        with tempfile.TemporaryDirectory(prefix="paida-delta-build-") as tmp:
            tmp = Path(tmp)
            forward, reverse = tmp / "forward.jsonl", tmp / "reversible.jsonl"
            result = create_delta_packages(base, target, forward, reverse)
            sha = hashlib.sha256(reverse.read_bytes()).hexdigest()
            manifest = {
                "format": "paida-reversible-delta", "format_version": 1,
                "base_generation": bg, "target_generation": tg,
                "schema_version": base.execute("PRAGMA user_version").fetchone()[0],
                "created_at": int(time.time()), "counts": result["reversible_counts"],
                "base_logical_sha256": result["base_hash"],
                "target_logical_sha256": result["target_hash"],
                "reversible_file": "reversible.jsonl",
                "reversible_sha256": sha, "reversible_bytes": reverse.stat().st_size,
            }
            output.parent.mkdir(parents=True, exist_ok=True)
            temp = output.with_name("." + output.name + ".partial")
            with zipfile.ZipFile(temp, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as z:
                z.write(reverse, "reversible.jsonl")
                z.writestr("manifest.json", json.dumps(manifest, ensure_ascii=False, sort_keys=True))
            with zipfile.ZipFile(temp) as z:
                if set(z.namelist()) != {"manifest.json", "reversible.jsonl"}:
                    raise RuntimeError("unexpected Delta package members")
                check = hashlib.sha256(z.read("reversible.jsonl")).hexdigest()
                if check != sha:
                    raise RuntimeError("Delta package checksum mismatch")
            os.replace(temp, output)
            print(json.dumps({"manifest": manifest, "package": str(output), "bytes": output.stat().st_size}, ensure_ascii=False))
    finally:
        base.close()
        target.close()

def apply(data_dir, package, binary, direction="forward"):
    data_dir, package = Path(data_dir), Path(package)
    with zipfile.ZipFile(package) as z:
        if set(z.namelist()) != {"manifest.json", "reversible.jsonl"}:
            raise RuntimeError("invalid Delta package members")
        manifest = json.loads(z.read("manifest.json"))
        payload = z.read("reversible.jsonl")
    if manifest.get("format") != "paida-reversible-delta" or manifest.get("format_version") != 1:
        raise RuntimeError("unsupported Delta format")
    if hashlib.sha256(payload).hexdigest() != manifest["reversible_sha256"]:
        raise RuntimeError("Delta checksum mismatch")
    expected = manifest["base_generation"] if direction == "forward" else manifest["target_generation"]
    target = manifest["target_generation"] if direction == "forward" else manifest["base_generation"]
    db_path = data_dir / "paida.db"
    db = connect(db_path)
    try:
        current = generation(db)
        if current == target:
            already = True
        elif current != expected:
            raise RuntimeError(f"generation conflict: database={current}, expected={expected}")
        else:
            already = False
            db.execute("PRAGMA foreign_keys=OFF")
            with tempfile.NamedTemporaryFile("wb", suffix=".jsonl", delete=False) as f:
                f.write(payload); delta_path = Path(f.name)
            try:
                apply_reversible_delta(db, delta_path, direction=direction, target_generation=target)
            finally:
                delta_path.unlink(missing_ok=True)
        actual_hash, _ = digest(db)
        expected_hash = manifest["target_logical_sha256"] if direction == "forward" else manifest["base_logical_sha256"]
        if actual_hash != expected_hash:
            raise RuntimeError(f"logical generation digest mismatch: expected={expected_hash}, actual={actual_hash}")
    finally:
        db.close()
    # Idempotent: if SQL committed before a crash, the generation marker tells
    # the retry to skip SQL and finish the durable Tantivy queue.
    subprocess.run([str(binary), "--data", str(data_dir), "index-update"], check=True)
    state = validate(data_dir)
    db = connect(db_path, True)
    try:
        if generation(db) != target:
            raise RuntimeError("generation marker did not reach target")
        pending = db.execute("SELECT COUNT(*) FROM index_tombstones").fetchone()[0]
        dirty = db.execute("SELECT COUNT(*) FROM urls WHERE dirty=1").fetchone()[0]
    finally:
        db.close()
    if pending or dirty:
        raise RuntimeError(f"index not synchronized: tombstones={pending}, dirty={dirty}")
    (data_dir / "generation.json").write_text(json.dumps({"generation": target, "updated_at": int(time.time())}) + "\n")
    print(json.dumps({"already_applied": already, "direction": direction, **state}, ensure_ascii=False))

def init(data_dir, requested_generation=None):
    data_dir = Path(data_dir)
    db = connect(data_dir / "paida.db")
    try:
        gen = requested_generation or generation(db) or str(uuid.uuid4())
        set_generation(db, gen)
    finally:
        db.close()
    validate(data_dir)
    (data_dir / "generation.json").write_text(json.dumps({"generation": gen, "created_at": int(time.time())}) + "\n")
    print(gen)

def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    i = sub.add_parser("init"); i.add_argument("--data", required=True); i.add_argument("--generation")
    b = sub.add_parser("build"); b.add_argument("--base", required=True); b.add_argument("--target", required=True); b.add_argument("--output", required=True)
    a = sub.add_parser("apply"); a.add_argument("--data", required=True); a.add_argument("--package", required=True); a.add_argument("--binary", required=True); a.add_argument("--direction", choices=("forward","reverse"), default="forward")
    v = sub.add_parser("validate"); v.add_argument("--data", required=True)
    args = p.parse_args()
    if args.cmd == "init": init(args.data, args.generation)
    elif args.cmd == "build": build(args.base, args.target, args.output)
    elif args.cmd == "validate": print(json.dumps(validate(args.data), ensure_ascii=False))
    else: apply(args.data, args.package, args.binary, args.direction)

if __name__ == "__main__":
    main()
