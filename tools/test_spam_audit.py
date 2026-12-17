"""Regression tests for the read-only spam audit SQL."""

import sqlite3
import unittest

from spam_audit import simhash_metrics


class SimHashMetricsTests(unittest.TestCase):
    def test_counts_pages_not_host_groups_and_excludes_missing_hashes(self):
        db = sqlite3.connect(":memory:")
        db.execute("CREATE TABLE urls(host TEXT, text_z BLOB, simhash INTEGER)")
        db.executemany(
            "INSERT INTO urls(host, text_z, simhash) VALUES (?, ?, ?)",
            [
                ("a.ir", b"text", 10),
                ("a.ir", b"text", 10),
                ("a.ir", b"text", 11),
                ("b.ir", b"text", 10),
                ("b.ir", b"text", 12),
                ("c.ir", None, 10),
                ("d.ir", b"text", None),
            ],
        )

        self.assertEqual(simhash_metrics(db), (5, 1, 1))
        db.close()

    def test_empty_corpus_returns_zeroes(self):
        db = sqlite3.connect(":memory:")
        db.execute("CREATE TABLE urls(host TEXT, text_z BLOB, simhash INTEGER)")
        self.assertEqual(simhash_metrics(db), (0, 0, 0))
        db.close()


if __name__ == "__main__":
    unittest.main()
