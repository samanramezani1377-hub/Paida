#!/usr/bin/env python3
"""Regression test that reversible Delta is valid newline-delimited JSON."""
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

from test_delta_proposal import apply_reversible_delta, create_reversible_delta, digest


class ReversibleDeltaSerializationTests(unittest.TestCase):
    def test_each_delta_record_is_one_json_line_and_round_trips(self):
        with tempfile.TemporaryDirectory(prefix="paida-delta-jsonl-") as tmp:
            root = Path(tmp)
            base = sqlite3.connect(root / "base.db")
            target = sqlite3.connect(root / "target.db")
            for db in (base, target):
                db.execute("CREATE TABLE pages (url TEXT PRIMARY KEY, title TEXT, body BLOB)")
            base.executemany(
                "INSERT INTO pages VALUES (?, ?, ?)",
                [("https://a.ir/", "old-a", sqlite3.Binary(b"\\x00a")),
                 ("https://b.ir/", "old-b", sqlite3.Binary(b"\\xffb"))],
            )
            base.commit()
            target.close()
            target = sqlite3.connect(root / "target.db")
            base.backup(target)
            target.execute("UPDATE pages SET title='new-a' WHERE url='https://a.ir/'")
            target.execute("DELETE FROM pages WHERE url='https://b.ir/'")
            target.execute("INSERT INTO pages VALUES ('https://c.ir/', 'new-c', X'010203')")
            target.commit()
            delta = root / "delta.jsonl"
            before_hash = digest(base)[0]
            target_hash = digest(target)[0]
            create_reversible_delta(base, target, delta)
            lines = delta.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 3)
            for line in lines:
                item = json.loads(line)
                self.assertIn(item["o"], ("insert", "update", "delete"))
                self.assertIn("before", item)
                self.assertIn("after", item)
            apply_reversible_delta(base, delta, "forward")
            self.assertEqual(digest(base)[0], target_hash)
            apply_reversible_delta(base, delta, "reverse")
            self.assertEqual(digest(base)[0], before_hash)
            base.close()
            target.close()


if __name__ == "__main__":
    unittest.main()
