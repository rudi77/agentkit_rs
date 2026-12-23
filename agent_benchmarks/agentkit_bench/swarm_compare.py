"""Compare one agent, sub-agents and the swarm shapes on small tasks.

Every variant gets the same task in a fresh directory. A deterministic check
decides whether the result is right, so no model judges another one. Measured
per run: right or wrong, wall-clock time, tokens, and whether the agent really
delegated (a variant that did not says nothing about swarms or sub-agents).

The agent runs with `-y` directly on this machine: use a container or a
machine where that is acceptable.
"""

import argparse
import json
import statistics
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

SHAPES = ["mesh", "kette", "stern", "baum", "pool"]
VARIANTS = ["single", "subagents", *SHAPES]


@dataclass(frozen=True)
class Task:
    name: str
    files: dict[str, str]
    prompt: str
    check: Callable[[Path], bool]


def answer_is(expected: object) -> Callable[[Path], bool]:
    def check(ws: Path) -> bool:
        try:
            return json.loads((ws / "answer.json").read_text()) == expected
        except (OSError, ValueError):
            return False

    return check


def python_passes(code: str) -> Callable[[Path], bool]:
    def check(ws: Path) -> bool:
        try:
            run = subprocess.run(
                [sys.executable, "-c", code], cwd=ws, capture_output=True, timeout=30
            )
        except subprocess.TimeoutExpired:
            return False
        return run.returncode == 0

    return check


def _reports() -> dict[str, str]:
    figures = {
        "north": (1200, 340, "The office moved in May."),
        "south": (980, 410, "Two people joined the team."),
        "east": (1510, 1490, "A flood closed the shop for six weeks."),
        "west": (760, 120, "The lease ends next year."),
    }
    return {
        f"reports/{region}.txt": (
            f"Annual report of the {region} branch\n\n{note}\n"
            f"Income for the year was {income} thousand. An earlier draft said "
            f"{income + 100}; that figure was wrong.\n"
            f"Costs came to {costs} thousand.\n"
        )
        for region, (income, costs, note) in figures.items()
    }


TASKS = [
    # Independent parts that are combined at the end, no code.
    Task(
        name="reports",
        files=_reports(),
        prompt=(
            "The directory reports/ holds the annual reports of four branches. Work out the "
            "profit (income minus costs, in thousand) of every branch. Write answer.json: an "
            'object {"profits": {branch: number}, "best": branch, "total": number}.'
        ),
        check=answer_is(
            {
                "profits": {"north": 860, "south": 570, "east": 20, "west": 640},
                "best": "north",
                "total": 2090,
            }
        ),
    ),
    # A decision between options with requirements spread over several people.
    Task(
        name="venue",
        files={
            "venues.md": (
                "| Venue | Seats | Price | Step-free | Kitchen |\n|---|---|---|---|---|\n"
                "| Harbour Hall | 120 | 900 | yes | no |\n"
                "| Old Mill | 80 | 600 | no | yes |\n"
                "| Garden House | 95 | 1100 | yes | yes |\n"
                "| City Loft | 90 | 1400 | yes | yes |\n"
            ),
            "notes/anna.txt": "We expect 85 guests. One of them uses a wheelchair.\n",
            "notes/ben.txt": "The caterer cooks on site, so we need a kitchen.\n",
            "notes/carla.txt": "The budget for the venue is 1200, not a cent more.\n",
        },
        prompt=(
            "Choose the venue from venues.md that meets every requirement in notes/. Write "
            'answer.json: an object {"venue": name, "rejected": {name: [reasons]}} where a reason '
            'is one of "seats", "price", "step-free", "kitchen". List every reason that applies, in '
            "this order."
        ),
        check=answer_is(
            {
                "venue": "Garden House",
                "rejected": {
                    "Harbour Hall": ["kitchen"],
                    "Old Mill": ["seats", "step-free"],
                    "City Loft": ["price"],
                },
            }
        ),
    ),
    # Several independent repairs in code.
    Task(
        name="bugs",
        files={
            "dates.py": (
                "def is_leap(year):\n"
                '    """Gregorian leap year."""\n'
                "    return year % 4 == 0\n"
            ),
            "text.py": (
                "def slug(title):\n"
                '    """Lower case, words joined by single hyphens, no other characters."""\n'
                '    return title.lower().replace(" ", "-")\n'
            ),
            "stats.py": (
                "def median(values):\n"
                '    """Median of a non-empty list; does not change the list."""\n'
                "    values.sort()\n"
                "    return values[len(values) // 2]\n"
            ),
        },
        prompt=(
            "Each of dates.py, text.py and stats.py holds one function that does not do what its "
            "docstring says. Fix all three. Keep names and signatures."
        ),
        check=python_passes(
            "from dates import is_leap\nfrom text import slug\nfrom stats import median\n"
            "assert [is_leap(y) for y in (1900, 2000, 2023, 2024)] == [False, True, False, True]\n"
            "assert slug('  Hello,  big World! ') == 'hello-big-world'\n"
            "v = [3, 1, 4, 2]\nassert median(v) == 2.5 and v == [3, 1, 4, 2]\n"
            "assert median([5, 1, 3]) == 3\n"
        ),
    ),
]


def command(binary: str, variant: str, task: Task, ws: Path, out: Path) -> list[str]:
    prompt = task.prompt
    args = [binary, "-w", str(ws), "-y", "--no-graph", "--no-project-instructions"]
    args += ["--usage-file", str(out / "usage.json"), "--trace", str(out / "trace")]
    if variant == "single":
        args += ["--no-subagents"]
    elif variant == "subagents":
        args += ["--no-swarm"]
        prompt += (
            "\n\nSolve this with sub-agents (tool 'task') and check their results before you finish."
        )
    else:
        spec = out / "spec.json"
        spec.write_text(json.dumps({"topologie": variant}))
        args += ["--swarm-spec", str(spec)]
        prompt += "\n\nSolve this with the 'swarm' tool and check its result before you finish."
    return [*args, "-p", prompt]


def delegated(trace: Path, variant: str) -> bool:
    """Did the agent delegate the way `variant` asks for? With a swarm shape the
    `task` tool is still there, but using it says nothing about the shape."""
    for file in trace.rglob("*.jsonl"):
        for line in file.read_text(errors="replace").splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            data = event.get("data") or {}
            if variant == "subagents":
                found = (data.get("tool_call") or {}).get("name") == "task"
            else:
                found = (data.get("structured") or {}).get("kind") == "swarm_result"
            if found:
                return True
    return False


def tokens(usage: Path) -> int | None:
    """Input plus output tokens of all agents; `None` if nothing was measured."""
    try:
        data = json.loads(usage.read_text())
        # A run without a model call writes 0, which is no measurement.
        return data["input_tokens"] + data["output_tokens"] or None
    except (OSError, ValueError, KeyError, TypeError):
        return None


def run_one(binary: str, variant: str, task: Task, timeout: int) -> dict:
    with tempfile.TemporaryDirectory(prefix="swarm-compare-") as tmp:
        ws, out = Path(tmp, "ws"), Path(tmp, "out")
        out.mkdir()
        for name, text in task.files.items():
            path = ws / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        started = time.monotonic()
        try:
            exit_code = subprocess.run(
                command(binary, variant, task, ws, out),
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=timeout,
            ).returncode
        except subprocess.TimeoutExpired:
            exit_code = None
        return {
            "task": task.name,
            "variant": variant,
            "passed": task.check(ws),
            "exit_code": exit_code,
            "seconds": round(time.monotonic() - started, 1),
            "tokens": tokens(out / "usage.json"),
            "delegated": delegated(out / "trace", variant),
        }


def table(rows: list[dict]) -> str:
    """One line per task and variant; time and tokens are medians."""
    lines = [
        "| Task | Variant | Passed | Exit 0 | Seconds | Tokens | Delegated |",
        "|---|---|---|---|---|---|---|",
    ]
    groups: dict[tuple[str, str], list[dict]] = {}
    for row in rows:
        groups.setdefault((row["task"], row["variant"]), []).append(row)
    for (task, variant), group in groups.items():
        n = len(group)
        measured = [r["tokens"] for r in group if r["tokens"] is not None]
        cells = [
            task,
            variant,
            f"{sum(r['passed'] for r in group)}/{n}",
            f"{sum(r['exit_code'] == 0 for r in group)}/{n}",
            f"{statistics.median(r['seconds'] for r in group):.1f}",
            f"{statistics.median(measured):.0f}" if measured else "not measured",
            f"{sum(r['delegated'] for r in group)}/{n}",
        ]
        lines.append(f"| {' | '.join(cells)} |")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    names = [t.name for t in TASKS]
    parser.add_argument("--binary", default="agentkit")
    parser.add_argument("--tasks", nargs="+", choices=names, default=names)
    parser.add_argument("--variants", nargs="+", choices=VARIANTS, default=VARIANTS)
    parser.add_argument("--repeat", type=int, default=3, help="runs per task and variant")
    parser.add_argument("--timeout", type=int, default=900, help="seconds per run")
    parser.add_argument("--out", type=Path, required=True, help="JSON lines, one per run")
    args = parser.parse_args(argv)

    args.out.parent.mkdir(parents=True, exist_ok=True)
    rows = []
    with args.out.open("w") as out:
        # Repetitions outside, so that a slow hour of the provider hits all
        # variants alike.
        for _ in range(args.repeat):
            for task in (t for t in TASKS if t.name in args.tasks):
                for variant in args.variants:
                    row = run_one(args.binary, variant, task, args.timeout)
                    rows.append(row)
                    out.write(json.dumps(row) + "\n")
                    out.flush()
                    print(json.dumps(row), file=sys.stderr)
    print(table(rows))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
