"""Offline checks of the summary of all runs."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from agentkit_bench import report

# The parts of a `JobResult` of Harbor 0.20.0 that the summary reads.
JOB_RESULT = {
    "id": "00000000-0000-0000-0000-000000000000",
    "n_total_trials": 4,
    "stats": {
        "n_completed_trials": 4,
        "evals": {
            "agentkit__terminal-bench": {
                "n_trials": 4,
                "n_errors": 0,
                "metrics": [{"mean": 0.75}],
                "reward_stats": {"reward": {"1.0": ["a", "b", "c"], "0.0": ["d"]}},
            }
        },
    },
}


class ReportTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.results = Path(tmp.name)
        results = patch.object(report, "RESULTS", self.results)
        results.start()
        self.addCleanup(results.stop)

    def harbor_score(self, result):
        job = self.results / "terminal_bench" / "job1"
        job.mkdir(parents=True, exist_ok=True)
        (job / "result.json").write_text(json.dumps(result))
        (row,) = report.harbor_rows("terminal_bench", "Terminal-Bench 2.0")
        return row["score"]

    def test_harbor_scores_come_from_the_metrics(self):
        self.assertEqual(self.harbor_score(JOB_RESULT), "agentkit__terminal-bench: 0.750")

    def test_without_a_metric_the_number_of_trials_is_shown(self):
        result = json.loads(json.dumps(JOB_RESULT))
        for metrics in ([], [{"mean": None}]):
            result["stats"]["evals"]["agentkit__terminal-bench"]["metrics"] = metrics
            self.assertEqual(self.harbor_score(result), "completed: 4")

    def test_the_local_swebench_evaluation_is_shown(self):
        run = self.results / "swebench" / "run1"
        run.mkdir(parents=True)
        (run / "preds.jsonl").write_text(json.dumps({"model_patch": "diff"}) + "\n")
        self.assertEqual(report.swebench_rows()[0]["score"], "Patches: 1/1")
        (run / "eval_local.json").write_text(json.dumps({"resolved": 0, "total": 5}))
        self.assertEqual(report.swebench_rows()[0]["score"], "resolved: 0/5")


if __name__ == "__main__":
    unittest.main()
