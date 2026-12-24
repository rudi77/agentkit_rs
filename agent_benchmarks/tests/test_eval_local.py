"""Offline checks of the local SWE-bench evaluation: a fake container answers."""

import argparse
import json
import tempfile
import unittest
from subprocess import CompletedProcess
from unittest import mock

from agentkit_bench.swebench import eval_local

TEST_PATCH = """diff --git a/sympy/printing/tests/test_ccode.py b/sympy/printing/tests/test_ccode.py
--- a/sympy/printing/tests/test_ccode.py
+++ b/sympy/printing/tests/test_ccode.py
@@ -1 +1,2 @@
 x
+y
"""
# The layout of sympy's `bin/test --verbose`.
LOG = """============================= test process starts ==============================
sympy/printing/tests/test_ccode.py[3]\x20
test_ccode_sqrt ok
test_ccode_Relational {status}
test_ccode_Pow ok                                                           [{file}]

============= tests finished: 3 passed, in 0.52 seconds ==============
"""


def evaluate(repo, code, log, pass_to_pass=(), fail_to_pass=("test_ccode_Relational",)):
    """Verdict on one instance; also returns the commands it ran."""
    commands = []

    class Container:
        def __init__(self, *_, **__): ...
        def __enter__(self): return self
        def __exit__(self, *_): ...
        def copy_in(self, *_): ...

        def exec(self, command, **_):
            commands.append(command)
            is_test = "conda activate" in command
            return CompletedProcess(command, code if is_test else 0, log if is_test else "", "")

    inst = {"instance_id": "x__x-1", "repo": repo, "test_patch": TEST_PATCH,
            "FAIL_TO_PASS": json.dumps(list(fail_to_pass)),
            "PASS_TO_PASS": json.dumps(list(pass_to_pass))}
    with tempfile.TemporaryDirectory() as tmp, \
            mock.patch.object(eval_local, "SwebenchContainer", Container):
        args = argparse.Namespace(tmp=tmp, pull_timeout=1, test_timeout=1,
                                  skip_pass_to_pass=False)
        return eval_local.evaluate(inst, "a patch", args), commands


class Sympy(unittest.TestCase):
    def test_runs_the_files_of_the_test_patch(self):
        result, commands = evaluate("sympy/sympy", 0, LOG.format(status="ok", file="OK"),
                                    ["test_ccode_sqrt", "test_ccode_Pow"])
        self.assertEqual(result["status"], "resolved", result)
        self.assertTrue(commands[-1].endswith(
            "bin/test -C --verbose sympy/printing/tests/test_ccode.py"), commands[-1])

    def test_no_test_ran_is_not_a_success(self):
        result, _ = evaluate("sympy/sympy", 0, "= tests finished: 0 passed, in 0.00 seconds =")
        self.assertEqual(result["status"], "eval_error", result)

    def test_a_failed_or_missing_test_counts_against_the_patch(self):
        failed = LOG.format(status="F", file="FAIL")
        self.assertEqual(evaluate("sympy/sympy", 1, failed)[0]["status"], "unresolved")
        broken = "sympy/printing/tests/test_ccode.py[?]   Failed to import [FAIL]"
        self.assertEqual(evaluate("sympy/sympy", 1, broken)[0]["status"], "unresolved")
        passed = LOG.format(status="ok", file="OK")
        result, _ = evaluate("sympy/sympy", 0, passed, ["test_ccode_gone"])
        self.assertEqual(result["status"], "regression", result)

    def test_one_failure_outweighs_the_same_name_in_another_file(self):
        failed, passed = LOG.format(status="F", file="FAIL"), LOG.format(status="ok", file="OK")
        for log in (failed + passed, passed + failed):
            self.assertEqual(evaluate("sympy/sympy", 1, log)[0]["status"], "unresolved")

    def test_an_incomplete_run_is_not_a_success(self):
        passed = LOG.format(status="ok", file="OK")
        self.assertEqual(evaluate("sympy/sympy", 124, passed)[0]["status"], "unresolved")
        result, _ = evaluate("sympy/sympy", 0, passed, fail_to_pass=())
        self.assertEqual(result["status"], "eval_error", result)


class OtherProjects(unittest.TestCase):
    def test_no_test_ran_is_not_a_verdict(self):
        self.assertEqual(evaluate("a/b", 5, "no tests ran in 0.01s")[0]["status"], "eval_error")
        self.assertEqual(evaluate("a/b", 0, "Ran 0 tests in 0.000s")[0]["status"], "eval_error")
        self.assertEqual(evaluate("a/b", 127, "python: not found")[0]["status"], "eval_error")
        unknown = "ERROR: not found: /testbed/a.py::test_ccode_Relational"
        self.assertEqual(evaluate("a/b", 4, unknown)[0]["status"], "eval_error")

    def test_code_that_does_not_import_counts_against_the_patch(self):
        for broken in ("__ ERROR collecting a.py __\nImportError: x\nERROR: not found: a.py::t",
                       "ImportError while loading conftest '/testbed/conftest.py'."):
            self.assertEqual(evaluate("a/b", 4, broken)[0]["status"], "unresolved")

    def test_the_exit_code_still_decides(self):
        self.assertEqual(evaluate("a/b", 0, "1 passed")[0]["status"], "resolved")
        self.assertEqual(evaluate("a/b", 1, "1 failed")[0]["status"], "unresolved")


if __name__ == "__main__":
    unittest.main()
