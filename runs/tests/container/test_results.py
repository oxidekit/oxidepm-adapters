import copy
import json
from pathlib import Path
import unittest

from results import fallback_summary, validate_summary


class SummaryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        schema = Path(__file__).resolve().parents[2] / "schemas/runs-summary.schema.json"
        cls.schema = json.loads(schema.read_text())

    def test_fallback_summary_conforms_to_the_runs_schema(self):
        statuses = ("PASS", "SKIP", "FAIL")
        results = [{
            "name": name, "status": status, "detail": reason, "log": f"scenarios/{name}.log",
            "log_sha256": "a" * 64, "ended_ms": 1,
        } for name, status, reason in zip(
            ("enable", "sandbox", "campaign"), statuses, ("", "no enforcement", "fixture failed")
        )]
        summary = fallback_summary("aarch64", results)
        validate_summary(summary, self.schema)
        self.assertEqual(summary["verdict"], "FAIL")
        self.assertEqual(summary["areas_declared"], ["enable", "sandbox", "campaign"])
        self.assertEqual(summary["areas_covered"], ["enable"])
        self.assertEqual([row["verdict"] for row in summary["rows"]], ["PASS", "FAIL"])
        self.assertEqual(fallback_summary("aarch64", results[:2])["verdict"], "PARTIAL PASS")
        self.assertEqual(fallback_summary("aarch64", results[1:2])["verdict"], "FAIL")

        for key, invalid in (("verdict", "SKIP"), ("code", None), ("log_sha256", "bad")):
            changed = copy.deepcopy(summary)
            changed["rows"][1][key] = invalid
            with self.subTest(key=key), self.assertRaises(AssertionError):
                validate_summary(changed, self.schema)
        del summary["tree_hash"]
        with self.assertRaises(AssertionError):
            validate_summary(summary, self.schema)


if __name__ == "__main__":
    unittest.main()
