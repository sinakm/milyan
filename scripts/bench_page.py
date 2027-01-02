#!/usr/bin/env python3
"""Builds the tables of docs/benchmarks.html from the raw results of runs.

    scripts/bench_page.py add <bench output dir> --name <id> --title <text> --commit <rev>
                              [--note <text>]... [--reviewed]
    scripts/bench_page.py render     write the tables again
    scripts/bench_page.py check      fail when the page does not match the results

`add` copies `results.jsonl` and `run.json`, which `milyan bench` writes, to
docs/benchmarks/<id>/ and renders the page. Nothing between the two markers in
the page is written by hand. Needs Python 3.9 and nothing else.
"""

import argparse
import collections
import datetime
import html
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
START = "<!-- runs: written by scripts/bench_page.py -->\n"
END = "<!-- runs end -->"
BENCHMARKS = {"local": "Tasks of our own", "terminal-bench": "Terminal-Bench 2"}

# What must not reach a public page unseen. A match is not always a leak: a
# task may have a /home of its own. So a person decides.
PRIVATE = {
    "home directory": r"/home/\w|/Users/\w|[A-Za-z]:\\+Users\\",
    "email address": r"[\w.+-]+@[\w-]+\.\w",
    "credential": r"\b(sk|pk|ghp|gho|xox[a-z])[-_][\w-]{8,}|AKIA[A-Z0-9]{12}|[Bb]earer [\w.-]{8,}",
    "private address": r"\b(10\.\d+|192\.168|172\.(1[6-9]|2\d|3[01]))\.\d+\.\d+\b",
    "internal host": r"\b[\w-]+\.(internal|corp|lan|intranet)\b",
}


class Problem(Exception):
    """Something the person who runs the script has to put right."""


def read_results(path):
    runs = []
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        try:
            run = json.loads(line)
            run["task"], run["run"], run["solved"], run["stop"], run["steps"]
        except (ValueError, KeyError, TypeError) as error:
            raise Problem(f"{path}:{number}: not a result of milyan bench ({error!r})") from None
        runs.append(run)
    if not runs:
        raise Problem(f"{path}: no results")
    seen = collections.Counter((run["task"], run["run"]) for run in runs)
    twice = [key for key, count in seen.items() if count > 1]
    if twice:
        raise Problem(f"{path}: the same run is there twice: {twice[0]}")
    return runs


def private_details(text):
    return [
        f"line {number}: {what}: {match[0]}"
        for number, line in enumerate(text.splitlines(), 1)
        for what, pattern in PRIVATE.items()
        for match in re.finditer(pattern, line)
    ]


def dollars(micro_usd):
    # Cut, not rounded, as `report.md` does.
    return f"${micro_usd // 1_000_000:,}.{micro_usd % 1_000_000 // 100:04}"


def plural(count, word):
    return f"{count:,} {word}" + ("" if count == 1 else "s")


def total_cost(runs):
    """None when the cost of any run is not known."""
    costs = [run["costMicroUsd"] for run in runs]
    return None if None in costs else sum(costs)


def row(name, runs):
    # As in `report.md`: a run the harness could not start used nothing, and
    # would pull every mean down.
    ran = [run for run in runs if run["stop"] is not None]
    solved = sum(run["solved"] is True for run in runs)
    endings = collections.Counter(run["stop"] or "harness error" for run in runs)
    endings = sorted(endings.items(), key=lambda item: (-item[1], item[0]))

    def mean(*keys):
        if not ran:
            return "none"
        return f"{sum(run[key] for run in ran for key in keys) // len(ran):,}"

    cost = total_cost(ran) if ran else None
    cells = [
        f"{solved}/{len(runs)}",
        ", ".join(f"{label} {count}" for label, count in endings),
        mean("steps"),
        mean("inputTokens", "cacheWriteInputTokens"),
        mean("cachedInputTokens"),
        mean("outputTokens"),
        "not known" if cost is None else dollars(cost // len(ran)),
        f"{sum(run['wallTimeMs'] for run in ran) / 1000 / len(ran):,.0f}" if ran else "none",
    ]
    cells = [
        f"<td>{html.escape(cell)}</td>" if place == 1 else f'<td class="num">{cell}</td>'
        for place, cell in enumerate(cells)
    ]
    return f'<tr><th scope="row">{html.escape(name)}</th>{"".join(cells)}</tr>\n'


HEAD = (
    '<tr><th scope="col">Task</th><th scope="col" class="num">Solved</th>'
    '<th scope="col">How runs ended</th>'
    + "".join(
        f'<th scope="col" class="num">{name}</th>'
        for name in ["Steps", "Input tokens", "Cached input", "Output tokens", "Cost", "Time (s)"]
    )
    + "</tr>"
)


def section(name, about, runs):
    text = html.escape
    tasks = collections.defaultdict(list)
    for run in runs:
        tasks[run["task"]].append(run)
    day = datetime.datetime.fromtimestamp(about["startedAt"], datetime.timezone.utc)
    commit = text(about["commit"])
    conditions = [
        BENCHMARKS.get(about["benchmark"], about["benchmark"])
        + (", selected tasks only" if about["selected"] else ""),
        f"model <code>{text(about['model'])}</code>",
        f"{about['sandbox']} sandbox",
        f"policy <code>{text(about['policy'])}</code>",
        f"at most {plural(about['maxSteps'], 'step')}",
        f"{plural(about['concurrency'], 'session')} at once",
    ]
    if about["judge"]:
        conditions.append(f"judge <code>{text(about['judge'])}</code>")
    solved = sum(run["solved"] is True for run in runs)
    unscored = sum(run["solved"] is None for run in runs)
    facts = [f"Solved {solved} of {plural(len(runs), 'run')} on {plural(len(tasks), 'task')}."]
    if unscored:
        facts.append(
            f"{plural(unscored, 'run')} could not be scored and "
            f"{'counts' if unscored == 1 else 'count'} as not solved."
        )
    cost = total_cost(runs)
    if cost is None:
        facts.append("The total cost is not known.")
    else:
        each = f", {dollars(cost // solved)} for each solved run" if solved else ""
        facts.append(f"All runs cost {dollars(cost)}{each}.")
    if len(runs) == len(tasks):
        facts.append("Each task ran once, so another attempt may come out differently.")
    notes = "".join(f"<p>{text(note)}</p>\n" for note in about["notes"])
    return (
        f'<h2 id="{name}">{text(about["title"])}</h2>\n'
        f'<p>{day.day} {day:%B %Y}, commit <a href="https://github.com/sinakm/milyan/commit/{commit}">'
        f"<code>{commit[:7]}</code></a>. {'; '.join(conditions)}.</p>\n"
        f"<p>{' '.join(facts)}</p>\n{notes}"
        f'<div class="tbl">\n<table>\n<thead>{HEAD}</thead>\n<tbody>\n'
        + "".join(row(task, tasks[task]) for task in sorted(tasks))
        + row("All", runs)
        + "</tbody>\n</table>\n</div>\n"
        "<p>Steps, tokens, cost and time are means per run, without runs that never started. Raw data: "
        f'<a href="benchmarks/{name}/results.jsonl">results</a>, '
        f'<a href="benchmarks/{name}/run.json">conditions</a>.</p>\n\n'
    )


def page_text(root):
    """The page as it is, and as the results say it should be."""
    now = (root / "docs/benchmarks.html").read_bytes().decode("utf-8")
    if now.count(START) != 1 or now.count(END) != 1:
        raise Problem("docs/benchmarks.html: the two markers of the runs are not there once each")
    found = []
    for folder in (root / "docs/benchmarks").glob("*/"):
        about = json.loads((folder / "run.json").read_text(encoding="utf-8"))
        found.append((about["startedAt"], folder.name, about, read_results(folder / "results.jsonl")))
    found.sort(key=lambda run: run[:2], reverse=True)
    before, rest = now.split(START)
    after = rest.split(END)[1]
    sections = "".join(section(*run[1:]) for run in found)
    return now, before + START + sections + END + after


def render(root):
    now, wanted = page_text(root)
    if now != wanted:
        (root / "docs/benchmarks.html").write_bytes(wanted.encode("utf-8"))


def add(root, args, commit):
    source = pathlib.Path(args.out)
    if not re.fullmatch(r"[a-z0-9]+(-[a-z0-9]+)*", args.name):
        raise Problem("--name: small letters, digits and single dashes only")
    page = (root / "docs/benchmarks.html").read_text(encoding="utf-8")
    target = root / "docs/benchmarks" / args.name
    if target.exists() or f'id="{args.name}"' in page:
        raise Problem(f"--name: {args.name} is taken")
    try:
        raw = (source / "results.jsonl").read_bytes()
        about = json.loads((source / "run.json").read_text(encoding="utf-8"))
    except OSError as error:
        raise Problem(f"not the output of a finished milyan bench: {error}") from None
    runs = read_results(source / "results.jsonl")
    about.update(title=args.title, commit=commit, notes=args.note)
    conditions = json.dumps(about, indent=2, ensure_ascii=False) + "\n"
    section(args.name, about, runs)  # Fails here when a condition is missing.
    found = private_details(raw.decode("utf-8")) + private_details(conditions)
    if found and not args.reviewed:
        raise Problem(
            "these may be private. Look at each, and pass --reviewed when all may be public:\n  "
            + "\n  ".join(found)
        )
    target.mkdir(parents=True)
    (target / "results.jsonl").write_bytes(raw)
    (target / "run.json").write_bytes(conditions.encode("utf-8"))
    render(root)


def commit_id(rev):
    found = subprocess.run(
        ["git", "-C", str(ROOT), "rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}"],
        capture_output=True, text=True,
    )
    if found.returncode:
        raise Problem(f"--commit: no commit {rev} in this repository")
    return found.stdout.strip()


def main():
    parser = argparse.ArgumentParser(description="Builds docs/benchmarks.html from raw results.")
    commands = parser.add_subparsers(dest="command", required=True)
    new = commands.add_parser("add", help="take in the output of one milyan bench")
    new.add_argument("out", help="output directory of milyan bench")
    new.add_argument("--name", required=True, help="directory and link name, such as tb2-first-ten")
    new.add_argument("--title", required=True, help="heading on the page")
    new.add_argument("--commit", required=True, help="commit the harness was built from")
    new.add_argument("--note", action="append", default=[], help="a paragraph, such as how tasks were chosen")
    new.add_argument("--reviewed", action="store_true", help="what looked private may be public")
    commands.add_parser("render", help="write the tables again")
    commands.add_parser("check", help="fail when the page does not match the results")
    args = parser.parse_args()
    try:
        if args.command == "add":
            add(ROOT, args, commit_id(args.commit))
            print(f"added docs/benchmarks/{args.name}. Now check by eye:")
            print("- the results file for private details the patterns do not know")
            print("- the introduction of the page, and the short tables in README.md and docs/index.html")
        elif args.command == "render":
            render(ROOT)
        else:
            now, wanted = page_text(ROOT)
            if now != wanted:
                raise Problem("docs/benchmarks.html does not match docs/benchmarks/. "
                              "Run scripts/bench_page.py render")
    except Problem as problem:
        sys.exit(f"error: {problem}")


if __name__ == "__main__":
    main()
