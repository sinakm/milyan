"""Tests of bench_page.py. Run: python3 -m unittest discover scripts"""

import argparse
import json
import pathlib
import tempfile
import unittest

import bench_page as page

ABOUT = {
    "benchmark": "terminal-bench", "model": "a<b", "dialect": "openai", "judge": None,
    "sandbox": "docker", "policy": "benchmark", "codeIndex": False, "repeats": 2,
    "concurrency": 1, "maxSteps": 40, "selected": True, "startedAt": 1798848000,
    "version": "0.1.0",
}


def result(task, run, solved=True, stop="completed", cost=1000, **more):
    return {
        "task": task, "run": run, "solved": solved, "stop": stop, "steps": 4,
        "inputTokens": 1000, "cachedInputTokens": 50, "cacheWriteInputTokens": 200,
        "outputTokens": 30, "costMicroUsd": cost, "wallTimeMs": 2000, "error": None, **more,
    }


class BenchPage(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = pathlib.Path(folder.name)
        (self.root / "docs").mkdir()
        self.html = self.root / "docs/benchmarks.html"
        self.html.write_bytes(f'<h1>x</h1>\n{page.START}{page.END}\n<h2 id="old">y</h2>\n'.encode())

    def add(self, runs, name="first", about=ABOUT, **options):
        out = self.root / "out"
        out.mkdir(exist_ok=True)
        (out / "results.jsonl").write_text("".join(json.dumps(run) + "\n" for run in runs))
        (out / "run.json").write_text(json.dumps(about))
        args = {"out": out, "name": name, "title": "First", "note": [], "reviewed": False, **options}
        page.add(self.root, argparse.Namespace(**args), "0123456789abcdef")
        return self.html.read_text()

    def test_every_run_counts_and_the_rest_of_the_page_stays(self):
        text = self.add([
            result("b", 1), result("b", 2, solved=False, stop="step limit"),
            result("a", 1, solved=None, stop=None, cost=0, steps=0, error="no image"),
        ])
        self.assertIn("Solved 1 of 3 runs on 2 tasks.", text)
        self.assertIn("1 run could not be scored and counts as not solved.", text)
        self.assertIn("All runs cost $0.0020, $0.0020 for each solved run.", text)
        self.assertIn("completed 1, harness error 1, step limit 1", text)
        # The run that never started is not in the means.
        self.assertIn('<td class="num">1,200</td>', text.split("All</th>")[1])
        self.assertIn("selected tasks only", text)
        self.assertIn("a&lt;b", text)
        self.assertTrue(text.startswith("<h1>x</h1>\n") and text.endswith('<h2 id="old">y</h2>\n'))

    def test_one_run_without_a_price_makes_the_cost_unknown(self):
        text = self.add([result("a", 1), result("b", 1, cost=None)])
        self.assertIn("The total cost is not known.", text)
        self.assertIn("Each task ran once", text)

    def test_costs_are_cut_like_in_the_report(self):
        self.assertEqual(page.dollars(4857), "$0.0048")
        self.assertEqual(page.dollars(1_234_567_890), "$1,234.5678")

    def test_the_newest_run_comes_first_and_rendering_again_changes_nothing(self):
        self.add([result("a", 1)])
        text = self.add([result("a", 1)], name="second", about={**ABOUT, "startedAt": 1798934400})
        self.assertLess(text.index('id="second"'), text.index('id="first"'))
        self.assertEqual(*page.page_text(self.root))

    def test_a_number_changed_by_hand_is_noticed(self):
        text = self.add([result("a", 1)])
        self.html.write_bytes(text.replace("1/1", "2/2").encode())
        self.assertNotEqual(*page.page_text(self.root))

    def test_what_may_be_private_is_held_back_until_a_person_looked(self):
        leaks = ["/home/someone/x", "C:\\Users\\someone", "a.person@example.com",
                 "sk-abcdefgh1234", "10.1.2.3", "build.internal"]
        for leak in leaks:
            with self.subTest(leak), self.assertRaisesRegex(page.Problem, "may be private"):
                self.add([result("a", 1, error=f"failed at {leak}")])
        self.assertFalse((self.root / "docs/benchmarks").exists())
        self.add([result("a", 1, error="/home/agent")], reviewed=True)

    def test_bad_input_is_refused(self):
        cases = {
            "twice": ([result("a", 1), result("a", 1)], {}),
            "no results": ([], {}),
            "not a result": ([{"task": "a"}], {}),
            "is taken": ([result("a", 1)], {"name": "old"}),
            "small letters": ([result("a", 1)], {"name": "../up"}),
        }
        for message, (runs, options) in cases.items():
            with self.subTest(message), self.assertRaisesRegex(page.Problem, message):
                self.add(runs, **options)


if __name__ == "__main__":
    unittest.main()
