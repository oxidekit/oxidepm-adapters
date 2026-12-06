import copy
import json
from pathlib import Path
import unittest

from results import fallback_summary, mentions, recipe_examples, validate_summary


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


PAGE = """# Example
```sh
# example: sample
# expect: exit 1, verdict PARTIAL PASS
oxidepm runs-campaign start sample.toml
```

```text
PARTIAL PASS
```

```toml
# example: sample
# file: configs/sample.toml
name = "sample"
```

```sh
# not run: needs a remote host
ssh host true
```
"""


class RecipeTests(unittest.TestCase):
    def test_marked_blocks_become_examples_and_unrun_blocks_are_listed(self):
        examples, skipped = recipe_examples("sample.md", PAGE)
        self.assertEqual([(row["name"], row["kind"]) for row in examples],
                         [("sample", "sh"), ("sample", "toml")])
        self.assertEqual(examples[0]["expect"], {"exit": 1, "check": ("verdict", "PARTIAL PASS")})
        self.assertEqual(examples[0]["output"], "PARTIAL PASS")
        self.assertEqual(examples[1]["file"], "configs/sample.toml")
        self.assertEqual(skipped, [(18, "needs a remote host")])

    def test_an_unmarked_block_is_refused(self):
        for block in ("```sh\noxidepm status\n```\n", "```toml\nname = 1\n```\n"):
            with self.subTest(block=block), self.assertRaisesRegex(AssertionError, "line 1"):
                recipe_examples("sample.md", block)

    def test_malformed_markers_are_refused(self):
        for body in (
            "```toml\n# example: a\nname = 1\n```\n",
            "```toml\n# example: a\n# file: ../out.toml\n```\n",
            "```toml\n# example: a\n# file: /abs.toml\n```\n",
            "```sh\n# example: a\n# expect: exit one\n```\n",
            "```sh\n# example: A_B\ntrue\n```\n",
            "```sh\n# example: a\n```\n```sh\ntrue\n",
        ):
            with self.subTest(body=body), self.assertRaises(AssertionError):
                recipe_examples("sample.md", body)

    def test_a_page_with_its_own_command_blocks_is_skipped(self):
        self.assertIsNone(recipe_examples("guard.md", "```sh test\ntrue\n```\n```sh\ntrue\n```\n"))

    def test_a_verdict_word_must_stand_alone(self):
        self.assertTrue(mentions("PASS\ncampaign done", "PASS"))
        self.assertFalse(mentions("PARTIAL PASS\ncampaign done", "PASS"))
        self.assertTrue(mentions("PARTIAL PASS", "PARTIAL PASS"))
        self.assertFalse(mentions("release NOT READY", "READY"))
        self.assertTrue(mentions("release NOT READY", "NOT READY"))
        self.assertTrue(mentions("sample flaky 70.0%", "flaky"))
        self.assertFalse(mentions("real-slower", "slower"))


if __name__ == "__main__":
    unittest.main()
