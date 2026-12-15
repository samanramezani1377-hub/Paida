"""Focused unit tests for the judge's freshness audit and query-set integrity."""

import unittest
from datetime import date

from judge import (
    current_persian_year,
    first_freshness_state,
    freshness_audit,
    freshness_evidence,
    is_time_sensitive,
)
from search_report import query_set_integrity


class FreshnessTests(unittest.TestCase):
    def setUp(self):
        self.today = date(2026, 12, 15)

    def test_persian_year_boundary(self):
        self.assertEqual(current_persian_year(self.today), 1405)
        self.assertEqual(current_persian_year(date(2026, 1, 1)), 1404)

    def test_current_persian_year_in_title(self):
        hit = {"title": "قیمت دلار امروز ۲۳ آذر ۱۴۰۵"}
        self.assertEqual(
            freshness_evidence(hit, self.today),
            {"status": "current", "year": 1405, "source": "title"},
        )

    def test_old_persian_year_in_title(self):
        hit = {"title": "نتایج کنکور سراسری سال ۱۴۰۴"}
        self.assertEqual(freshness_evidence(hit, self.today)["status"], "old")

    def test_gregorian_years(self):
        self.assertEqual(
            freshness_evidence({"title": "News published in 2026"}, self.today)["status"],
            "current",
        )
        self.assertEqual(
            freshness_evidence({"title": "News published in 2025"}, self.today)["status"],
            "old",
        )

    def test_excerpt_fallback(self):
        result = freshness_evidence(
            {"title": "قیمت روز", "excerpt": "آخرین به‌روزرسانی ۲۲ آذر ۱۴۰۵"},
            self.today,
        )
        self.assertEqual(result, {"status": "current", "year": 1405, "source": "excerpt"})

    def test_month_day_without_year_is_inferred(self):
        hit = {"title": "قیمت دلار امروز ۲۳ آذر"}
        self.assertEqual(freshness_evidence(hit, self.today),
            {"status": "current", "year": 1405, "source": "title"})

    def test_unanchored_number_is_not_a_date(self):
        hit = {"title": "اخبار پرسپولیس: 1342"}
        self.assertEqual(freshness_evidence(hit, self.today),
            {"status": "undated", "year": None, "source": None})

    def test_future_month_day_uses_previous_plausible_year(self):
        hit = {"title": "خبر ۱۲ دی"}
        self.assertEqual(freshness_evidence(hit, self.today)["status"], "old")

    def test_undated_result(self):
        self.assertEqual(
            freshness_evidence({"title": "صفحه اصلی"}, self.today)["status"],
            "undated",
        )

    def test_bare_year_in_title_beats_page_text(self):
        hit = {"title": "شرایط ثبت نام ۱۴۰۴", "excerpt": "تأسیس در سال ۱۳۹۱"}
        self.assertEqual(freshness_evidence(hit, self.today),
            {"status": "old", "year": 1404, "source": "title"})

    def test_year_mentioned_in_page_text_is_not_a_date(self):
        hit = {"title": "انتخاب رشته", "excerpt": "دانشگاه آزاد در سال ۱۳۶۱ تأسیس شد"}
        self.assertEqual(freshness_evidence(hit, self.today)["status"], "undated")

    def test_query_intent_detection(self):
        self.assertTrue(is_time_sensitive("نتایج کنکور سراسری"))
        self.assertTrue(is_time_sensitive("قیمت گوشی امروز"))
        self.assertTrue(is_time_sensitive("منابع کنکور تجربی"))
        self.assertTrue(is_time_sensitive("نمونه سوال امتحان نهایی"))
        self.assertFalse(is_time_sensitive("کارتون کودکانه"))

    def test_no_result_is_counted_without_index_error(self):
        row = {
            "query": "قیمت روز خودرو",
            "hits": [],
            "time_sensitive": True,
            "freshness": [],
        }
        self.assertEqual(first_freshness_state(row), "no_result")
        self.assertIn("no result 1", freshness_audit([row])[0])


class QuerySetTests(unittest.TestCase):
    def test_evaluation_set_has_no_duplicate_or_malformed_rows(self):
        lines = query_set_integrity()
        self.assertIn("duplicate query texts 0", lines[0])
        self.assertIn("malformed rows 0", lines[0])
        self.assertIn("video 20", lines[1])
        self.assertIn("education 25", lines[1])


if __name__ == "__main__":
    unittest.main()
