"""Lokale SWE-bench-Auswertung — ohne Cloud, ohne Kontingent.

    uv run python -m agentkit_bench.swebench.eval_local \
        --predictions D:/…/preds.jsonl --run-id smoke-20260722-205659

Warum es das gibt: die Cloud-Auswertung über `sb-cli` hat in diesem Projekt
30 Einreichungen ausnahmslos als `failed` gemeldet — auch einen Patch, der
nachweislich korrekt ist (`django__django-10914`: der `FAIL_TO_PASS`-Test ist
ohne den Patch rot und mit ihm grün). Kein einziger landete in `unresolved`,
der Kategorie für „angewendet, aber Tests rot". Eine Zahl, die einen richtigen
Patch als Fehlschlag führt, misst nicht die Qualität der Patches.

Das Verfahren ist exakt das von SWE-bench, nur hier statt dort:

1. Eval-Image der Instanz besorgen (mit Spiegel-Rückfall, siehe `ensure_image`
   — das CDN von Docker Hub bricht regelmäßig mit EOF ab).
2. `test_patch` des Datensatzes anwenden — er bringt die Tests erst mit.
3. `model_patch` des Laufs anwenden. Schlägt das fehl, ist die Instanz
   `patch_failed` und nicht etwa gelöst.
4. `FAIL_TO_PASS` laufen lassen: müssen alle grün werden.
5. `PASS_TO_PASS` laufen lassen: dürfen nicht kaputtgehen (abschaltbar).

Gelöst = beides grün. Das Erfolgssignal ist der EXIT-CODE des Testlaufs, nicht
die Textausgabe: pytest und Djangos `runtests.py` liefern 0, wenn die
ausgewählten Tests durchgelaufen sind. Ausgaben zu parsen wäre je Projekt eine
eigene Fehlerquelle.

sympy is the exception. Its `bin/test` selects files, not tests, and returns 0
when nothing matches. The data set names bare functions there, so the test files
of `test_patch` run as a whole, and the verdict comes from the log, as in the
official harness. A run in which no test could start is `eval_error`; code that
no longer imports counts against the patch.
"""

from __future__ import annotations

import argparse
import json
import re
import shlex
import sys
from pathlib import Path

from rich.console import Console
from rich.table import Table

from agentkit_bench.config import results_dir
from agentkit_bench.swebench.docker_env import SwebenchContainer, image_for

console = Console(stderr=True)

TEST_PATCH_DEST = "/tmp/test_patch.diff"
MODEL_PATCH_DEST = "/tmp/model_patch.diff"

# Conda-Umgebung der Eval-Images. Ohne sie läuft das falsche Python.
ACTIVATE = "source /opt/miniconda3/bin/activate && conda activate testbed 2>/dev/null; "


def normalize_test_id(test: str) -> str:
    """Djangos Testnamen kommen im unittest-Format `name (pfad.Klasse)`.

    `runtests.py` will den Punkt-Pfad `pfad.Klasse.name`. Ohne die Umformung
    findet es den Test nicht und meldet Erfolg für null gelaufene Tests — der
    gefährlichste aller Ausgänge.
    """
    test = test.strip()
    if test.endswith(")") and " (" in test:
        name, _, rest = test.partition(" (")
        return f"{rest[:-1]}.{name}"
    return test


# Ein Punkt-Pfad aus Bezeichnern — das Einzige, was `runtests.py` als Label lädt.
_PUNKT_PFAD = re.compile(r"^[A-Za-z_]\w*(\.[A-Za-z_]\w*)+$")


def adressierbar(repo: str, tests: list[str]) -> list[str]:
    """Die Tests, die sich per Kommandozeile überhaupt ansprechen lassen.

    Bei Django führt der Datensatz einen Test, der einen Docstring hat, unter
    dessen erster ZEILE statt unter seinem Namen („Make sure
    HttpResponseRedirect works with lazy strings"). Das offizielle Harness stört
    das nicht: es lässt ganze Testmodule laufen und sucht die Namen im Protokoll.
    Hier wird jeder Name als Label übergeben — `runtests.py` versucht dann, ein
    MODUL dieses Namens zu importieren, scheitert, und die Instanz galt als
    `regression`.

    Gemessen 2026-11-21 mit den GOLD-Patches der ersten 25 Instanzen: 11 von 25
    Referenzlösungen kamen als `regression` zurück. Was sich nicht ansprechen
    lässt, wird deshalb ausgelassen und im Ergebnis gezählt, statt dem Patch
    angelastet zu werden.
    """
    if repo != "django/django":
        return tests
    return [t for t in tests if _PUNKT_PFAD.match(normalize_test_id(t))]


def test_command(repo: str, tests: list[str]) -> str:
    """Der Testaufruf des jeweiligen Projekts.

    Nur zwei Projekte in SWE-bench Lite weichen von pytest ab; für alles andere
    ist `pytest` richtig. Bewusst eine kleine Tabelle statt der vollständigen
    `MAP_REPO_VERSION_TO_SPECS` des offiziellen Harness: die brauchte das
    `swebench`-Paket als Abhängigkeit, und die Kommandos unterscheiden sich
    innerhalb eines Projekts über die Versionen hinweg nicht.
    """
    if repo == "django/django":
        # shlex.quote wie in den anderen Zweigen. Ohne das zerbrach die
        # Kommandozeile an Test-IDs mit Anführungszeichen: `django__django-10914`
        # kam im Lauf 2026-08-08 als `regression` zurück, obwohl die Ursache
        # `bash: -c: unexpected EOF while looking for matching '` war — die
        # Instanz wurde nie geprüft, nur falsch etikettiert.
        ids = " ".join(shlex.quote(normalize_test_id(t)) for t in tests)
        return f"./tests/runtests.py --verbosity 1 {ids}"
    if repo == "sympy/sympy":
        # Files, see `sympy_test_files`.
        return "bin/test -C --verbose " + " ".join(shlex.quote(t) for t in tests)
    return "python -m pytest -rA -q " + " ".join(shlex.quote(t) for t in tests)


# Die Shell selbst ist gescheitert, nicht der Test. Eine Auswertung darf ihre
# eigenen Pannen nicht dem Agenten anlasten: `django__django-10914` stand im Lauf
# 2026-08-08 als `regression` in der Tabelle, während in `detail` ein
# `unexpected EOF while looking for matching '` lag — die Instanz war nie geprüft
# worden, zählte aber als kaputtgemacht.
SHELL_PANNE = (
    "unexpected EOF while looking for matching",
    "syntax error: unexpected end of file",
    "syntax error near unexpected token",
    "Argument list too long",
)


def shell_kaputt(res) -> str | None:
    """Grund, falls die Kommandozeile selbst zerbrach — sonst None."""
    text = (res.stdout or "") + (res.stderr or "")
    for muster in SHELL_PANNE:
        if muster in text:
            return f"{muster} — Kommandozeile der AUSWERTUNG zerbrochen, Instanz ungeprüft"
    return None


def not_checked(res) -> str | None:
    """Why this run says nothing about the patch, or None."""
    if (grund := shell_kaputt(res)):
        return grund
    text = (res.stdout or "") + (res.stderr or "")
    # The shell could not start the test program.
    if res.returncode in (126, 127):
        return f"the test program did not start: {text[-300:]}"
    # pytest: 5 = no tests collected, 4 = unknown test ID (then none runs), but
    # also a test file that does not import, which is the fault of the patch.
    # Django: success for an empty selection.
    unknown = res.returncode == 4 and "not found: " in text and not re.search(
        r"ERROR collecting|ImportError while", text)
    if unknown or res.returncode == 5 or re.search(r"^Ran 0 tests\b", text, re.M):
        return "no test ran, instance not checked"
    return None


def sympy_test_files(test_patch: str) -> list[str]:
    """The test files that `test_patch` adds or changes."""
    files = re.findall(r"^\+\+\+ b/(\S+\.py)\s*$", test_patch, re.M)
    return [f for f in files if f.rsplit("/", 1)[-1].startswith("test_")]


def sympy_results(log: str) -> dict[str, bool]:
    """Test name -> passed, from the log of `bin/test --verbose`.

    One line per test, `test_name ok`. The last one of a file also carries the
    result of the file: `test_name ok      [OK]`. A name can occur in several
    files; it passed if it passed in all of them.
    """
    lines = re.findall(r"^(test\w*) (.*?)(?:\s+\[(?:OK|FAIL)\])?\s*$", log, re.M)
    results: dict[str, bool] = {}
    for name, rest in lines:
        results[name] = results.get(name, True) and rest == "ok"
    return results


def sympy_verdict(res, fail_to_pass: list[str], pass_to_pass: list[str]) -> dict:
    """Status of an instance from one run of its test files."""
    log = (res.stdout or "") + (res.stderr or "")
    if res.returncode == 124:  # `SwebenchContainer.exec`: the time is up
        return {"status": "unresolved", "detail": f"not finished in time\n{log[-800:]}"}
    results = sympy_results(res.stdout or "")
    # With an error code the patch may have broken the import: that counts.
    if not results and res.returncode == 0:
        return {"status": "eval_error", "detail": "no test ran, instance not checked"}
    for status, tests in (("unresolved", fail_to_pass), ("regression", pass_to_pass)):
        if missing := [t for t in tests if not results.get(t)]:
            return {"status": status, "detail": f"not passed: {missing[:10]}\n{log[-800:]}"}
    return {"status": "resolved", "tests_ausgelassen": 0}


def evaluate(inst: dict, patch: str, args: argparse.Namespace) -> dict:
    """Eine Instanz bewerten. Gibt den Status plus die Belege zurück."""
    iid = inst["instance_id"]
    if not patch.strip():
        return {"instance_id": iid, "status": "empty_patch"}

    with SwebenchContainer(image_for(iid), pull_timeout=args.pull_timeout) as c:
        c.exec("git checkout -q .", workdir="/testbed", timeout=120)
        Path(args.tmp).mkdir(parents=True, exist_ok=True)
        tp = Path(args.tmp) / f"{iid}.test.diff"
        mp = Path(args.tmp) / f"{iid}.model.diff"
        # newline="\n": ein Patch mit CRLF wird von `git apply` abgelehnt, und
        # dieser Treiber läuft unter Windows.
        tp.write_text(inst["test_patch"], encoding="utf-8", newline="\n")
        mp.write_text(patch, encoding="utf-8", newline="\n")
        c.copy_in(tp, TEST_PATCH_DEST)
        c.copy_in(mp, MODEL_PATCH_DEST)

        angewendet = c.exec(f"git apply {TEST_PATCH_DEST}", workdir="/testbed", timeout=120)
        if angewendet.returncode != 0:
            return {"instance_id": iid, "status": "test_patch_failed",
                    "detail": angewendet.stderr[-500:]}
        angewendet = c.exec(f"git apply {MODEL_PATCH_DEST}", workdir="/testbed", timeout=120)
        if angewendet.returncode != 0:
            return {"instance_id": iid, "status": "patch_failed",
                    "detail": angewendet.stderr[-500:]}

        if inst["repo"] == "sympy/sympy":
            files = sympy_test_files(inst["test_patch"])
            f2p = json.loads(inst["FAIL_TO_PASS"])
            if not files or not f2p:
                return {"instance_id": iid, "status": "eval_error",
                        "detail": "no test file in test_patch or no FAIL_TO_PASS test, "
                                  "instance not checked"}
            res = c.exec(ACTIVATE + test_command(inst["repo"], files),
                         workdir="/testbed", timeout=args.test_timeout)
            if (grund := not_checked(res)):
                return {"instance_id": iid, "status": "eval_error", "detail": grund}
            p2p = [] if args.skip_pass_to_pass else json.loads(inst["PASS_TO_PASS"])
            return {"instance_id": iid,
                    **sympy_verdict(res, f2p, p2p)}

        f2p_alle = json.loads(inst["FAIL_TO_PASS"])
        f2p = adressierbar(inst["repo"], f2p_alle)
        if not f2p:
            return {"instance_id": iid, "status": "eval_error",
                    "detail": "kein FAIL_TO_PASS-Test per Label ansprechbar, Instanz ungeprüft"}
        ausgelassen = len(f2p_alle) - len(f2p)
        res = c.exec(ACTIVATE + test_command(inst["repo"], f2p),
                     workdir="/testbed", timeout=args.test_timeout)
        if (grund := not_checked(res)):
            return {"instance_id": iid, "status": "eval_error", "detail": grund}
        if res.returncode != 0:
            return {"instance_id": iid, "status": "unresolved",
                    "detail": (res.stdout + res.stderr)[-800:]}

        p2p_alle = json.loads(inst["PASS_TO_PASS"])
        p2p = adressierbar(inst["repo"], p2p_alle)
        ausgelassen += len(p2p_alle) - len(p2p)
        if p2p and not args.skip_pass_to_pass:
            # In Blöcken: manche Instanzen haben hunderte, und eine
            # Kommandozeile hat auch unter Linux eine Grenze.
            for i in range(0, len(p2p), 50):
                res = c.exec(ACTIVATE + test_command(inst["repo"], p2p[i:i + 50]),
                             workdir="/testbed", timeout=args.test_timeout)
                if (grund := not_checked(res)):
                    return {"instance_id": iid, "status": "eval_error", "detail": grund}
                if res.returncode != 0:
                    return {"instance_id": iid, "status": "regression",
                            "detail": (res.stdout + res.stderr)[-800:]}

        return {"instance_id": iid, "status": "resolved", "tests_ausgelassen": ausgelassen}


def main() -> int:
    ap = argparse.ArgumentParser(description="SWE-bench lokal auswerten")
    ap.add_argument("--predictions", required=True, help="preds.jsonl des Laufs")
    ap.add_argument("--run-id", required=True)
    ap.add_argument("--dataset", default="princeton-nlp/SWE-bench_Lite")
    ap.add_argument("--split", default="test")
    ap.add_argument("--limit", type=int, default=0, help="0 = alle")
    ap.add_argument("--instance-id", action="append", default=[])
    ap.add_argument("--skip-pass-to-pass", action="store_true",
                    help="nur FAIL_TO_PASS prüfen (schneller, weniger streng)")
    ap.add_argument("--test-timeout", type=int, default=1800)
    ap.add_argument("--pull-timeout", type=int, default=3600)
    ap.add_argument("--tmp", default=".eval-tmp")
    args = ap.parse_args()

    preds = {}
    with open(args.predictions, encoding="utf-8") as f:
        for line in f:
            if line.strip():
                row = json.loads(line)
                preds[row["instance_id"]] = row.get("model_patch", "")
    if args.instance_id:
        preds = {k: v for k, v in preds.items() if k in set(args.instance_id)}
    if args.limit > 0:
        preds = dict(list(preds.items())[: args.limit])
    if not preds:
        console.print("[red]Keine Predictions gefunden.[/red]")
        return 1

    from datasets import load_dataset

    ds = load_dataset(args.dataset, split=args.split)
    instanzen = {r["instance_id"]: r for r in ds if r["instance_id"] in preds}
    fehlend = set(preds) - set(instanzen)
    if fehlend:
        console.print(f"[yellow]nicht im Datensatz, übersprungen: {sorted(fehlend)}[/yellow]")

    ergebnisse = []
    for n, (iid, patch) in enumerate(sorted(preds.items()), 1):
        if iid not in instanzen:
            continue
        console.print(f"[dim]({n}/{len(preds)})[/dim] {iid} …")
        try:
            r = evaluate(instanzen[iid], patch, args)
        except Exception as e:  # ein kaputter Container darf den Lauf nicht beenden
            r = {"instance_id": iid, "status": "error", "detail": f"{type(e).__name__}: {e}"}
        ergebnisse.append(r)
        console.print(f"    → [bold]{r['status']}[/bold]")

    out = results_dir("swebench", args.run_id) / "eval_local.json"
    gelöst = [r["instance_id"] for r in ergebnisse if r["status"] == "resolved"]
    bericht = {
        "run_id": args.run_id,
        "dataset": args.dataset,
        "split": args.split,
        "total": len(ergebnisse),
        "resolved": len(gelöst),
        "resolved_ids": gelöst,
        "results": ergebnisse,
    }
    out.write_text(json.dumps(bericht, indent=2, ensure_ascii=False), encoding="utf-8")

    t = Table(title=f"SWE-bench lokal — {args.run_id}")
    t.add_column("Status")
    t.add_column("Anzahl", justify="right")
    from collections import Counter

    for status, anzahl in Counter(r["status"] for r in ergebnisse).most_common():
        t.add_row(status, str(anzahl))
    console.print(t)
    quote = 100.0 * len(gelöst) / len(ergebnisse) if ergebnisse else 0.0
    console.print(f"[bold]resolved: {len(gelöst)}/{len(ergebnisse)} ({quote:.1f} %)[/bold]")
    console.print(f"Bericht: {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
