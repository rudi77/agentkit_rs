"""Offline checks of the swarm comparison: a script stands in for agentkit."""

import json
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path

from agentkit_bench import swarm_compare as sc

FAKE = """#!{python}
import json, pathlib, sys
a = sys.argv
get = lambda name: a[a.index(name) + 1]
ws = pathlib.Path(get("-w"))
swarm = "--swarm-spec" in a
if swarm:
    shape = json.loads(pathlib.Path(get("--swarm-spec")).read_text())["topologie"]
    trace = pathlib.Path(get("--trace")); trace.mkdir()
    (trace / "t.jsonl").write_text('{{"data": {{"structured": {{"kind": "swarm_result"}}}}}}')
    if shape == "baum":
        (ws / "answer.json").write_text({answer!r})
pathlib.Path(get("--usage-file")).write_text('{{"input_tokens": 70, "output_tokens": 30}}')
"""
REPORTS = {
    "profits": {"north": 860, "south": 570, "east": 20, "west": 640},
    "best": "north",
    "total": 2090,
}


class SwarmCompareTests(unittest.TestCase):
    def test_runs_checks_and_summarizes(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp, "agentkit")
            fake.write_text(FAKE.format(python=sys.executable, answer=json.dumps(REPORTS)))
            fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
            out, printed = Path(tmp, "r", "rows.jsonl"), StringIO()
            args = ["--binary", str(fake), "--tasks", "reports", "--repeat", "2"]
            args += ["--variants", "single", "baum", "--out", str(out)]
            with redirect_stdout(printed), redirect_stderr(StringIO()):
                sc.main(args)
            self.assertEqual(len(out.read_text().splitlines()), 4)
        self.assertRegex(printed.getvalue(), r"\| reports \| single \| 0/2 \| 2/2 \| .* \| 100 \| 0/2 \|")
        self.assertRegex(printed.getvalue(), r"\| reports \| baum \| 2/2 \| 2/2 \| .* \| 100 \| 2/2 \|")

    def test_only_the_delegation_of_the_variant_counts(self):
        grep, task = ({"tool_call": {"name": name, "args": {}}} for name in ("grep", "task"))
        swarm = {"structured": {"kind": "swarm_result"}}
        cases = [(grep, None), (task, "subagents"), (swarm, "baum")]
        with tempfile.TemporaryDirectory() as tmp:
            for data, counts_for in cases:
                Path(tmp, "t.jsonl").write_text(json.dumps({"data": data}))
                for variant in ("subagents", "baum"):
                    self.assertEqual(sc.delegated(Path(tmp), variant), variant == counts_for)

    def test_untouched_files_do_not_pass(self):
        for task in sc.TASKS:
            with tempfile.TemporaryDirectory() as tmp:
                for name, text in task.files.items():
                    path = Path(tmp, name)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(text)
                self.assertFalse(task.check(Path(tmp)), task.name)

    def test_the_code_check_accepts_a_right_solution(self):
        fixed = {
            "dates.py": "import calendar\nis_leap = calendar.isleap\n",
            "text.py": "import re\ndef slug(t): return '-'.join(re.findall('[a-z0-9]+', t.lower()))\n",
            "stats.py": "from statistics import median\n",
        }
        task = next(t for t in sc.TASKS if t.name == "bugs")
        with tempfile.TemporaryDirectory() as tmp:
            for name, text in fixed.items():
                Path(tmp, name).write_text(text)
            self.assertTrue(task.check(Path(tmp)))


if __name__ == "__main__":
    unittest.main()
