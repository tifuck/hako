"""Run with python3 daemon/topbar/test_cli_usage.py; no CLIs required."""
from pathlib import Path
import runpy
import unittest


build_grok_payload = runpy.run_path(
    str(Path(__file__).with_name("fetch-cli-usage.py"))
)["build_grok_payload"]
END = "2030-01-02T00:00:00Z"
WEEK = {"type": "WEEKLY", "end": END}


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
