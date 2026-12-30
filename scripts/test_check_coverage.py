"""Exercise coverage publication guards with synthetic LCOV records."""

import contextlib
import io
import tempfile
import unittest
from pathlib import Path

from check_coverage import main, parse_report


def report(source="src/main.rs", found=2, hit=1):
    return f"SF:{source}\nLF:{found}\nLH:{hit}\nend_of_record\n"


class CoverageValidationTests(unittest.TestCase):
    def test_multiple_records_and_windows_paths(self):
        records = parse_report(report() + report("C:\\project\\assets\\ui\\app.js", 4, 3))
        self.assertEqual(records, [("src/main.rs", 2, 1), ("C:/project/assets/ui/app.js", 4, 3)])

    def test_empty_malformed_and_incomplete_reports_fail(self):
        for text in ("", report(found=0, hit=0), report(hit=3), report(hit=-1),
                     report(found="NaN"), "SF:src/main.rs\nLF:2\nLH:1\n",
                     "LF:2\nLH:1\nend_of_record\n", report().replace("LH:1", "LF:2\nLH:1"),
                     report().replace("end_of_record\n", "SF:src/other.rs\n")):
            with self.subTest(text=text), self.assertRaises(ValueError):
                parse_report(text)

    def test_floor_and_required_sources_are_checked_for_every_report(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "coverage.lcov"
            path.write_text(report(), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(main([str(path), "--minimum-percent", "50", "--require-source", "src/main.rs"]), 0)
                self.assertEqual(main([str(path), "--minimum-percent", "50.01"]), 1)
                self.assertEqual(main([str(path), "--require-source", "assets/ui/app.js"]), 1)
                path.write_text(report(hit=0), encoding="utf-8")
                self.assertEqual(main([str(path), "--require-source", "src/main.rs"]), 1)

    def test_counters_cannot_be_attributed_to_a_later_source(self):
        with self.assertRaisesRegex(ValueError, "before source"):
            parse_report("LF:1\nLH:1\nSF:assets/ui/app.js\nend_of_record\n")

    def test_missing_and_empty_reports_fail_even_after_valid_report(self):
        with tempfile.TemporaryDirectory() as directory:
            valid = Path(directory) / "valid.lcov"
            invalid = Path(directory) / "invalid.lcov"
            valid.write_text(report(), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(main([str(valid), str(invalid)]), 1)
                invalid.write_text("", encoding="utf-8")
                self.assertEqual(main([str(valid), str(invalid)]), 1)

    def test_invalid_floor_is_a_command_usage_error(self):
        for value in ("nan", "inf", "-1", "101"):
            with self.subTest(value=value), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as error:
                    main(["unused.lcov", "--minimum-percent", value])
                self.assertEqual(error.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
