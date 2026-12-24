#!/usr/bin/env python3
"""Regression coverage for CDC audit rows containing nullable title values."""
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

from test_delta_proposal import (
    install_cdc_prototype,
    mutate,
    validate_cdc_update_images,
)


class CdcNullTitleTests(unittest.TestCase):
    def test_realistic_null_title_is_preserved_and_does_not_break_validation(self):
        with tempfile.TemporaryDirectory(prefix="paida-cdc-null-title-") as tmp:
            db = sqlite3.connect(Path(tmp) / "paida.db")
            db.execute(
                """CREATE TABLE urls (
                    url TEXT PRIMARY KEY,
                    host TEXT NOT NULL,
                    title TEXT,
                    dirty INTEGER NOT NULL DEFAULT 0
                )"""
            )
            db.executemany(
                "INSERT INTO urls(url, host, title, dirty) VALUES (?, ?, ?, 0)",
                [
                    ("https://a.example/", "a.example", None),
                    ("https://b.example/", "b.example", "Existing title"),
                ],
            )
            db.commit()

            install_cdc_prototype(db)
            changes = mutate(db)
            self.assertEqual(changes["updated"], "https://a.example/")

            payload = db.execute(
                """SELECT old_row_json, new_row_json
                   FROM delta_change_log
                   WHERE table_name='urls' AND operation='update'
                   ORDER BY id DESC LIMIT 1"""
            ).fetchone()
            old_image, new_image = validate_cdc_update_images(payload)

            self.assertIsNone(old_image["title"])
            self.assertEqual(new_image["title"], " [delta-probe-update]")
            operations = {
                row[0]
                for row in db.execute(
                    "SELECT DISTINCT operation FROM delta_change_log"
                )
            }
            self.assertEqual(operations, {"insert", "update", "delete"})
            db.close()

    def test_missing_old_or_new_image_fails_with_clear_error(self):
        with self.assertRaisesRegex(RuntimeError, "both OLD and NEW"):
            validate_cdc_update_images((None, json.dumps({"title": "updated"})))
        with self.assertRaisesRegex(RuntimeError, "both OLD and NEW"):
            validate_cdc_update_images((json.dumps({"title": "old"}), None))


if __name__ == "__main__":
    unittest.main()
