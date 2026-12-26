"""Run with python3 daemon/topbar/test_cli_usage.py; no CLIs required."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch


build_grok_payload = runpy.run_path(
    str(Path(__file__).with_name("fetch-cli-usage.py"))
)["build_grok_payload"]
END = "2030-01-02T00:00:00Z"
WEEK = {"type": "WEEKLY", "end": END}


class Helper(unittest.TestCase):
    def test_path_lookup_and_override(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {"PATH": tmp, "HOME": tmp}, clear=True):
            for name in ("claude", "codex", "grok"):
                (Path(tmp) / name).touch(mode=0o755)
            script = str(Path(__file__).with_name("fetch-cli-usage.py"))
            usage = runpy.run_path(script)
            for name in ("claude", "codex", "grok"):
                self.assertEqual(usage[name.upper() + "_BIN"], str(Path(tmp) / name))
            os.environ["CODEX_BIN"] = "/custom/codex"
            self.assertEqual(runpy.run_path(script)["CODEX_BIN"], "/custom/codex")

    def test_batch_without_jq_isolates_invalid_payloads(self):
        with tempfile.TemporaryDirectory() as tmp:
            for tool in ("readlink", "dirname", "mktemp", "rm"):
                (Path(tmp) / tool).symlink_to("/usr/bin/" + tool)
            helper = Path(tmp) / "mock.py"
            helper.write_text('''import json, sys
print(json.dumps({"status": "ok", "available": True, "display_percent": 0,
                  "weekly_percent": True if sys.argv[1] == "grok" else 32}))
''')
            result = subprocess.check_output(
                ["/usr/bin/bash", Path(__file__).with_name("fetch-ai-usage.sh")],
                env={"PATH": tmp, "CLI_HELPER": str(helper)},
            )
            batch = json.loads(result)
            self.assertEqual(batch["chatgpt"]["display_percent"], 0)
            self.assertEqual(batch["claude"]["weekly_percent"], 32)
            self.assertEqual(batch["grok"]["reason"], "invalid_response")


class GrokUsage(unittest.TestCase):
    def test_reported_zero_wins_over_monthly_amounts(self):
        payload = build_grok_payload({"config": {
            "currentPeriod": WEEK, "creditUsagePercent": 0,
            "monthlyLimit": 100, "used": 25,
        }})
        self.assertTrue(payload["usage_reported"])
        self.assertEqual(payload["weekly_percent"], 0)
        self.assertEqual(payload["period_name"], "weekly")
        self.assertEqual(payload["weekly_reset_at"], END)

    def test_monthly_fallback_does_not_use_weekly_reset(self):
        payload = build_grok_payload({"config": {
            "currentPeriod": WEEK, "monthlyLimit": 100, "used": 25,
        }})
        self.assertEqual(payload["weekly_percent"], 25)
        self.assertFalse(payload["usage_reported"])
        self.assertEqual(payload["period_name"], "monthly")
        self.assertIsNone(payload["weekly_reset_at"])

    def test_monthly_amounts_keep_monthly_reset(self):
        payload = build_grok_payload({
            "config": {"currentPeriod": {"type": "MONTHLY", "end": END}},
            "monthlyLimit": {"val": 200}, "used": {"value": 25},
        })
        self.assertEqual(payload["weekly_percent"], 12.5)
        self.assertEqual(payload["period_name"], "monthly")
        self.assertEqual(payload["weekly_reset_at"], END)

    def test_period_alone_is_not_zero_or_a_missing_plan(self):
        payload = build_grok_payload({"config": {"currentPeriod": WEEK}})
        self.assertEqual(payload["status"], "unavailable")
        self.assertEqual(payload["reason"], "usage_unknown")
        self.assertIsNone(payload.get("weekly_percent"))
        self.assertEqual(build_grok_payload({})["reason"], "no_subscription")


if __name__ == "__main__":
    unittest.main()
