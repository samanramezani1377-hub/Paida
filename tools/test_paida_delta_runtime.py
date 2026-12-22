#!/usr/bin/env python3
"""Small-fixture tests for the production Delta package runtime."""
import json
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ENGINE = ROOT / "tools" / "paida_delta_runtime.py"

def make_data(path, generation, rows):
    path.mkdir()
    (path / "index3").mkdir()
    (path / "index3.built").write_text("")
    db = sqlite3.connect(path / "paida.db")
    db.executescript("""
      CREATE TABLE urls(url TEXT PRIMARY KEY, title TEXT, dirty INTEGER NOT NULL DEFAULT 0);
      CREATE TABLE anchors(url TEXT NOT NULL, source TEXT NOT NULL, text TEXT, PRIMARY KEY(url,source));
      CREATE TABLE index_tombstones(url TEXT PRIMARY KEY, created_at INTEGER NOT NULL);
      CREATE TABLE paida_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
    """)
    db.executemany("INSERT INTO urls(url,title,dirty) VALUES(?,?,?)", rows)
    db.execute("INSERT INTO paida_meta(key,value) VALUES('generation',?)", (generation,))
    db.commit(); db.close()

def main():
    with tempfile.TemporaryDirectory(prefix="paida-runtime-test-") as tmp:
        tmp = Path(tmp)
        base, target = tmp / "base", tmp / "target"
        make_data(base, "G0", [("https://a.ir/", "old", 0), ("https://b.ir/", "remove", 0)])
        make_data(target, "G1", [("https://a.ir/", "new", 0), ("https://c.ir/", "insert", 0)])
        for p in (base, target):
            db = sqlite3.connect(p / "paida.db")
            db.execute("INSERT INTO anchors VALUES(?,?,?)", ("https://a.ir/", "https://src.ir/", "anchor"))
            db.commit(); db.close()
        package = tmp / "current.zip"
        subprocess.run([sys.executable, str(ENGINE), "build", "--base", str(base),
                        "--target", str(target), "--output", str(package)], check=True,
                       capture_output=True, text=True)
        stub = tmp / "index-update"
        stub.write_text("""#!/usr/bin/env python3
import sqlite3,sys
p=sys.argv[sys.argv.index('--data')+1]
c=sqlite3.connect(p+'/paida.db')
c.execute('DELETE FROM index_tombstones')
c.execute('UPDATE urls SET dirty=0')
c.commit();c.close()
""")
        stub.chmod(0o755)
        cmd=[sys.executable,str(ENGINE),"apply","--data",str(base),"--package",str(package),
             "--binary",str(stub)]
        subprocess.run(cmd,check=True,capture_output=True,text=True)
        db=sqlite3.connect(base/"paida.db")
        assert db.execute("SELECT title FROM urls WHERE url='https://a.ir/'").fetchone()[0]=="new"
        assert db.execute("SELECT 1 FROM urls WHERE url='https://b.ir/'").fetchone() is None
        assert db.execute("SELECT title FROM urls WHERE url='https://c.ir/'").fetchone()[0]=="insert"
        assert db.execute("SELECT value FROM paida_meta WHERE key='generation'").fetchone()[0]=="G1"
        assert db.execute("SELECT COUNT(*) FROM index_tombstones").fetchone()[0]==0
        db.close()
        # A retry after a successful SQL commit is idempotent and only drains
        # any pending Tantivy work; it never replays the logical row mutations.
        subprocess.run(cmd,check=True,capture_output=True,text=True)
    print("production Delta runtime fixture tests passed")

if __name__ == "__main__":
    main()
