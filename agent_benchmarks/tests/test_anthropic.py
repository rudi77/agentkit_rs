"""Offline checks for the native Anthropic benchmark arm."""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from agentkit_bench import config, report
from agentkit_bench.swebench import run_swebench as swe
from agentkit_bench.swebench.docker_env import ExecResult


@patch.dict(os.environ, {
    "OPENAI_MODEL": "proxy-model",
    "OPENAI_API_KEY": "proxy-only",
    "AZURE_OPENAI_API_KEY": "azure-only",
    "ANTHROPIC_API_KEY": "native-only",
    "ANTHROPIC_MODEL": "test-model",
    "ANTHROPIC_EFFORT": "high",
    "ANTHROPIC_BASE_URL": "https://example.invalid",
}, clear=True)
class NativeAnthropicTests(unittest.TestCase):
    def test_existing_arms_do_not_get_the_anthropic_key(self):
        self.assertEqual(config.agentkit_provider(), "openai")
        self.assertEqual(config.bench_model_name(), "agentkit-proxy-model")
        for provider in ("auto", "openai", "azure", "demo"):
            self.assertNotIn("ANTHROPIC_API_KEY", config.agentkit_container_env(provider))
        azure = config.agentkit_container_env("azure", model_name="azure/deployment")
        self.assertEqual(azure["AZURE_OPENAI_DEPLOYMENT"], "deployment")

    def test_harbor_model_override_and_provider_isolation(self):
        os.environ["AGENTKIT_PROVIDER"] = "anthropic"
        env = config.agentkit_container_env(model_name="anthropic/override")
        self.assertEqual(env["ANTHROPIC_MODEL"], "override")
        self.assertEqual(env["ANTHROPIC_EFFORT"], "high")
        self.assertEqual(env["ANTHROPIC_BASE_URL"], "https://example.invalid")
        self.assertNotIn("OPENAI_API_KEY", env)
        self.assertNotIn("AZURE_OPENAI_API_KEY", env)
        self.assertNotIn("ANTHROPIC_API_KEY", config.agentkit_container_env("demo"))

    def test_prediction_label_respects_overrides_and_defaults(self):
        del os.environ["ANTHROPIC_MODEL"]
        self.assertEqual(config.bench_model_name("anthropic"), "agentkit-anthropic-default")
        os.environ["BENCH_MODEL_NAME"] = "comparison"
        self.assertEqual(config.bench_model_name("anthropic"), "comparison")

    def test_swe_missing_key_stops_before_loading_data(self):
        del os.environ["ANTHROPIC_API_KEY"]
        with (
            patch.object(sys, "argv", ["swebench", "--provider", "anthropic"]),
            patch.object(sys, "stderr"),
            patch.object(swe, "load_instances") as load,
            self.assertRaises(SystemExit) as error,
        ):
            swe.main()
        self.assertEqual(error.exception.code, 2)
        load.assert_not_called()

    def test_swe_cli_overrides_config_and_reports_native_model(self):
        instance = {"instance_id": "test__fixture-1", "problem_statement": "Example"}
        argv = ["swebench", "--provider", "anthropic", "--run-id", "test"]
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(sys, "argv", argv),
            patch.object(swe, "load_instances", return_value=[instance]),
            patch.object(swe, "binary_path", return_value=Path("agentkit")),
            patch.object(swe, "SwebenchContainer") as container,
            patch.object(swe, "console"),
            patch.object(report, "RESULTS", Path(tmp)),
        ):
            os.environ["BENCH_RESULTS_DIR"] = tmp
            execute = container.return_value.__enter__.return_value.exec
            execute.return_value = ExecResult(0, "", "")
            self.assertEqual(swe.main(), 0)
            (call,) = [c for c in execute.call_args_list if "env" in c.kwargs]
            self.assertIn("--provider anthropic", call.args[0])
            self.assertEqual(call.kwargs["env"]["ANTHROPIC_API_KEY"], "native-only")
            run = Path(tmp) / "swebench" / "test"
            self.assertNotIn("native-only", (run / "metadata.json").read_text())
            pred = json.loads((run / "preds.jsonl").read_text())
            self.assertEqual(pred["model_name_or_path"], "agentkit-test-model")
            self.assertEqual(report.swebench_rows()[0]["model"], "test-model")
