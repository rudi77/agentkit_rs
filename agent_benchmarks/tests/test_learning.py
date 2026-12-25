"""The learning benchmark reads .env first and scores no run that never started."""

import argparse
import os
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

from agentkit_bench.learning import run_learning


class LearningTest(unittest.TestCase):
    def test_the_defaults_come_from_dotenv(self):
        fake = types.ModuleType("dotenv")
        fake.load_dotenv = lambda _path: os.environ.update(
            AGENTKIT_PROVIDER="demo", BENCH_AGENT_FLAGS="--strategy react")
        seen = []

        def trial(*args):
            seen.append(args[-1])
            raise KeyboardInterrupt  # one is enough

        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.dict(sys.modules, dotenv=fake), \
                mock.patch.dict(os.environ, BENCH_RESULTS_DIR=tmp), \
                mock.patch.object(sys, "argv", ["run_learning"]), \
                mock.patch.object(run_learning, "find_binary", lambda: Path("agentkit")), \
                mock.patch.object(run_learning, "run_trial", trial), \
                self.assertRaises(KeyboardInterrupt):
            for name in ("AGENTKIT_PROVIDER", "BENCH_AGENT_FLAGS"):
                os.environ.pop(name, None)
            run_learning.main()
        self.assertEqual(seen[0].provider, "demo")
        self.assertEqual(seen[0].agent_flags, "--strategy react")

    def test_a_refused_configuration_ends_the_benchmark(self):
        args = argparse.Namespace(provider="demo", max_steps=1, timeout=9, agent_flags="--system 'in English'")
        refused = subprocess.CompletedProcess([], 3, "", "[ERROR] provider is not configured")
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(run_learning.subprocess, "run", return_value=refused) as run, \
                self.assertRaises(SystemExit) as end:
            run_learning.run_agent(Path("agentkit"), Path(tmp), Path(tmp), Path(tmp) / "trace",
                                   run_learning.task_names()[0], "nograph", args)
        self.assertIn("provider is not configured", str(end.exception))
        # Quoted options stay together, as in the other benchmarks.
        self.assertIn("in English", run.call_args.args[0])


if __name__ == "__main__":
    unittest.main()
