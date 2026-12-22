#!/usr/bin/env python3
"""Small deterministic tests for reversible logical Delta (no production data)."""
import sqlite3
import tempfile
import unittest
from pathlib import Path

from test_delta_proposal import (
    apply_reversible_delta,
    backup,
    create_reversible_delta,
    create_delta_packages,
    apply_delta,
    digest,
)


class ReversibleDeltaTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="paida-reversible-unit-")
        self.root = Path(self.tmp.name)
        self.base_path = self.root / "base.db"
        self.target_path = self.root / "target.db"
        self.delta_path = self.root / "delta.jsonl"
        db = sqlite3.connect(self.base_path)
        db.execute("PRAGMA foreign_keys=ON")
        db.executescript("""
            CREATE TABLE parents (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                payload BLOB
            );
            CREATE TABLE children (
                id INTEGER PRIMARY KEY,
                parent_id INTEGER NOT NULL REFERENCES parents(id),
                value TEXT NOT NULL
            );
            INSERT INTO parents VALUES (1, 'before-one', X'0001FF');
            INSERT INTO parents VALUES (2, 'before-two', X'ABCD');
            INSERT INTO children VALUES (10, 1, 'child-before');
            INSERT INTO children VALUES (20, 2, 'child-to-delete');
        """)
        db.commit()
        target = sqlite3.connect(self.target_path)
        db.backup(target)
        target.close()
        db.close()

    def tearDown(self):
        self.tmp.cleanup()

    def test_forward_reverse_forward_and_interrupted_reverse(self):
        base = sqlite3.connect(self.base_path)
        target = sqlite3.connect(self.target_path)
        try:
            base_hash, _ = digest(base)
            target.execute("PRAGMA foreign_keys=ON")
            target.execute("UPDATE parents SET name=?, payload=? WHERE id=1",
                           ("after-one", sqlite3.Binary(b"\\x00\\x02\\xfe")))
            target.execute("DELETE FROM children WHERE id=20")
            target.execute("DELETE FROM parents WHERE id=2")
            target.execute("INSERT INTO parents VALUES (3, 'after-three', X'102030')")
            target.execute("INSERT INTO children VALUES (30, 3, 'new-child')")
            target.execute("UPDATE children SET value='child-after' WHERE id=10")
            target.commit()
            target_hash, _ = digest(target)

            counts = create_reversible_delta(base, target, self.delta_path)
            self.assertGreaterEqual(counts["insert"], 2)
            self.assertGreaterEqual(counts["update"], 2)
            self.assertGreaterEqual(counts["delete"], 2)

            apply_reversible_delta(base, self.delta_path, "forward")
            self.assertEqual(digest(base)[0], target_hash)

            attempted = apply_reversible_delta(
                base, self.delta_path, "reverse", rollback_after=1
            )
            self.assertEqual(attempted, 1)
            self.assertEqual(digest(base)[0], target_hash)

            apply_reversible_delta(base, self.delta_path, "reverse")
            self.assertEqual(digest(base)[0], base_hash)
            self.assertEqual(base.execute("PRAGMA foreign_key_check").fetchall(), [])

            apply_reversible_delta(base, self.delta_path, "forward")
            self.assertEqual(digest(base)[0], target_hash)
            self.assertEqual(base.execute("PRAGMA foreign_key_check").fetchall(), [])
        finally:
            base.close()
            target.close()

    def test_reversible_delta_is_captured_before_forward_delta_application(self):
        base = sqlite3.connect(self.base_path)
        target = sqlite3.connect(self.target_path)
        try:
            target.execute("UPDATE parents SET name='target-generation' WHERE id=1")
            target.execute("DELETE FROM children WHERE id=20")
            target.commit()
            original_hash = digest(base)[0]
            target_hash = digest(target)[0]

            # This is the real-data workflow order: capture reversible images
            # while base is still the original generation, then apply forward.
            create_reversible_delta(base, target, self.delta_path)
            apply_reversible_delta(base, self.delta_path, "forward")
            self.assertEqual(digest(base)[0], target_hash)

            apply_reversible_delta(base, self.delta_path, "reverse")
            self.assertEqual(digest(base)[0], original_hash)
        finally:
            base.close()
            target.close()

    def test_combined_package_builder_matches_independent_digests_and_round_trips(self):
        base = sqlite3.connect(self.base_path)
        target = sqlite3.connect(self.target_path)
        try:
            target.execute("UPDATE parents SET name='combined-target' WHERE id=1")
            target.execute("DELETE FROM children WHERE id=20")
            target.execute("INSERT INTO parents VALUES (3, 'new-parent', X'0102')")
            target.commit()
            expected_base = digest(base)[0]
            expected_target = digest(target)[0]
            forward_path = self.root / "forward.jsonl"
            reversible_path = self.root / "combined-reversible.jsonl"

            result = create_delta_packages(base, target, forward_path, reversible_path)
            self.assertEqual(result["base_hash"], expected_base)
            self.assertEqual(result["target_hash"], expected_target)
            self.assertGreater(result["forward_counts"]["delete"], 0)
            self.assertGreater(result["reversible_counts"]["insert"], 0)

            apply_delta(base, forward_path)
            self.assertEqual(digest(base)[0], expected_target)
            apply_reversible_delta(base, reversible_path, "reverse")
            self.assertEqual(digest(base)[0], expected_base)
        finally:
            base.close()
            target.close()

    def test_reverse_refuses_unexpected_generation(self):
        base = sqlite3.connect(self.base_path)
        target = sqlite3.connect(self.target_path)
        try:
            target.execute("UPDATE parents SET name='target' WHERE id=1")
            target.commit()
            create_reversible_delta(base, target, self.delta_path)
            apply_reversible_delta(base, self.delta_path, "forward")
            base.execute("UPDATE parents SET name='unexpected' WHERE id=1")
            base.commit()
            with self.assertRaisesRegex(RuntimeError, "Delta conflict"):
                apply_reversible_delta(base, self.delta_path, "reverse")
            self.assertEqual(
                base.execute("SELECT name FROM parents WHERE id=1").fetchone()[0],
                "unexpected",
            )
        finally:
            base.close()
            target.close()


if __name__ == "__main__":
    unittest.main()
