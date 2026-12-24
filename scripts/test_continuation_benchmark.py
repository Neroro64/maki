import unittest

import continuation_benchmark as bench


class BenchmarkReportTests(unittest.TestCase):
    def sample(self, time=100):
        return {
            "format": 1,
            "messages": 1000,
            "session_bytes": 2000,
            "request_bytes_total": 4000,
            "requests": 2,
            "tool_calls": 1,
            "final_messages": 1004,
            **{metric: time for metric in bench.METRICS},
        }

    def test_summary_uses_medians_and_rejects_workload_drift(self):
        report = bench.summarize([self.sample(100), self.sample(300), self.sample(200)])
        self.assertEqual(report["median_ns"]["continuation_ns"], 200)
        changed = self.sample()
        changed["messages"] += 4
        with self.assertRaisesRegex(ValueError, "workload changed"):
            bench.summarize([self.sample(), changed])

    def test_budget_accepts_boundary_and_flags_regression(self):
        baseline = bench.summarize([self.sample(100)])
        boundary = bench.summarize([self.sample(120)])
        slower = bench.summarize([self.sample(130)])
        self.assertEqual(bench.compare(boundary, baseline, 20), {})
        self.assertEqual(set(bench.compare(slower, baseline, 20)), set(bench.METRICS))

    def test_budget_rejects_invalid_or_incompatible_baseline(self):
        current = bench.summarize([self.sample()])
        baseline = bench.summarize([self.sample()])
        del baseline["median_ns"]["load_ns"]
        with self.assertRaisesRegex(TypeError, "missing load_ns"):
            bench.compare(current, baseline, 20)
        baseline["median_ns"]["load_ns"] = 0
        with self.assertRaisesRegex(ValueError, "invalid load_ns"):
            bench.compare(current, baseline, 20)
        baseline = bench.summarize([self.sample()])
        baseline["workload"]["messages"] += 4
        with self.assertRaisesRegex(ValueError, "workload differs"):
            bench.compare(current, baseline, 20)
        with self.assertRaisesRegex(ValueError, "threshold"):
            bench.compare(current, current, float("nan"))


if __name__ == "__main__":
    unittest.main()
