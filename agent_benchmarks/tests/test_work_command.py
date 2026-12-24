"""Offline checks of the `agentkit work` command line of the harness."""

import os
import shlex
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

from agentkit_bench import config
from agentkit_bench.swebench import run_swebench as swe

WORK_CLI = Path(__file__).parents[2] / "agentkit_work" / "src" / "cli"


class WorkCommandTests(unittest.TestCase):
    @patch.dict(os.environ, {"BENCH_WORK": "1"}, clear=True)
    def test_agentkit_work_knows_the_default_options(self):
        command = swe.agent_command(20, "demo", "/testbed")
        self.assertIn("work run", command)
        self.assertIn(config.STANDARD_AGENT_FLAGS, command)
        source = (WORK_CLI / "run_options.rs").read_text(encoding="utf-8")
        options = [w for w in shlex.split(config.STANDARD_AGENT_FLAGS) if w.startswith("-")]
        self.assertTrue(options)
        for option in options:
            self.assertTrue(f'"{option}"' in source, f"`work run` does not know {option}")

    @unittest.skipUnless(shutil.which("bash") and os.name == "posix", "needs a POSIX shell")
    def test_a_run_without_a_started_item_is_recognized(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / "work dir" / "p" / "work.jsonl"
            check = ["bash", "-c", config.work_started(str(journal.parents[1]))]
            self.assertNotEqual(subprocess.run(check).returncode, 0)
            journal.parent.mkdir(parents=True)
            journal.write_text('{"kind":"project_created"}\n')
            self.assertNotEqual(subprocess.run(check).returncode, 0)
            journal.write_text('{"kind":"work_item_claimed"}\n')
            self.assertEqual(subprocess.run(check).returncode, 0)

    def test_the_event_name_is_the_one_of_the_journal(self):
        source = (WORK_CLI.parent / "event.rs").read_text(encoding="utf-8")
        self.assertIn('#[serde(tag = "kind", rename_all = "snake_case")]', source)
        self.assertIn("    WorkItemClaimed {", source)

    @patch.dict(os.environ, {"BENCH_WORK": "1"}, clear=True)
    def test_a_docker_run_that_never_started_is_an_error_and_not_a_result(self):
        def container_with(started: bool) -> MagicMock:
            container = MagicMock()

            def answer(command, **_):
                code = 0
                if "work run" in command:
                    code = 1
                elif command.startswith("grep"):
                    code = 0 if started else 1
                return SimpleNamespace(returncode=code, stdout="", stderr="[ERROR] refused")

            container.exec.side_effect = answer
            container.__enter__.return_value = container
            return container

        args = SimpleNamespace(
            provider="demo",
            max_steps=5,
            run_id="r",
            task_timeout=5,
            cleanup_images=False,
            model_name="m",
        )
        task = {"instance_id": "a__b-1", "problem_statement": "p", "repo": "a/b"}
        with (
            patch.object(swe, "SwebenchContainer") as container,
            patch.object(swe, "binary_path"),
            patch.object(swe, "render_task", return_value="task"),
            tempfile.TemporaryDirectory() as tmp,
            patch.object(swe, "results_dir", return_value=Path(tmp)),
        ):
            container.return_value = container_with(started=False)
            with self.assertRaisesRegex(RuntimeError, "refused"):
                swe.run_instance_docker(task, args)
            container.return_value = container_with(started=True)
            prediction, _ = swe.run_instance_docker(task, args)
            self.assertEqual(prediction["model_patch"], "")


if __name__ == "__main__":
    unittest.main()
