import json
from pathlib import Path
import subprocess
import sys
import unittest

from bench_measure import measure, percentiles, RSS_UNIT_BYTES


class BenchmarkMeasurementTests(unittest.TestCase):
    def test_nearest_rank_uses_observed_values_and_preserves_missing_metrics(self):
        self.assertEqual(percentiles(reversed(range(1, 101))), {"p50": 50, "p95": 95, "p99": 99})
        self.assertEqual(percentiles([2, None, 7]), {"p50": 2, "p95": 7, "p99": 7})
        self.assertEqual(percentiles([None, None]), {"p50": None, "p95": None, "p99": None})

    def test_one_small_stock_workload_yields_json_samples(self):
        runner = Path(__file__).with_name("bench_measure.py")
        result = subprocess.run([sys.executable, "-B", str(runner), "listener-poll",
                                 "--trials", "3", "--warmups", "1"],
                                capture_output=True, text=True, timeout=15, check=True)
        report = json.loads(result.stdout)
        self.assertEqual(report["workload"], "listener-poll")
        self.assertEqual(report["command"][-1], "packaging/bench_listener_poll.py")
        self.assertEqual(report["cache_policy"], {"fresh_process_and_home_per_trial": True,
                                                 "warmup_trials": 1, "host_os_caches": "uncontrolled"})
        self.assertEqual(report["trial_count"], 3)
        self.assertEqual(len(report["samples"]), 3)
        self.assertTrue(all(sample["wall_ms"] > 0 for sample in report["samples"]))
        self.assertEqual(report["summary"]["wall_ms"]["p99"], max(sample["wall_ms"] for sample in report["samples"]))
        if sys.platform in RSS_UNIT_BYTES:
            self.assertTrue(all(sample["cpu_ms"] > 0 and sample["peak_rss_bytes"] > 0 for sample in report["samples"]))
        else:
            self.assertTrue(all(sample["cpu_ms"] is None and sample["peak_rss_bytes"] is None for sample in report["samples"]))

    def test_wall_only_fallback_and_child_failure(self):
        command = [sys.executable, "-B", "-c"]
        sample = measure(command + ["pass"], None)
        self.assertGreater(sample["wall_ms"], 0)
        self.assertIsNone(sample["cpu_ms"])
        self.assertIsNone(sample["peak_rss_bytes"])
        with self.assertRaisesRegex(RuntimeError, "status 3"):
            measure(command + ["raise SystemExit(3)"], None)


if __name__ == "__main__":
    unittest.main()
