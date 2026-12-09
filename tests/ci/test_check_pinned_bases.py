import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from check_pinned_bases import problems

PINNED = "example:1@sha256:" + "a" * 64


class PinnedBaseTest(unittest.TestCase):
    def test_pinned_stages_and_scratch(self):
        source = f"FROM {PINNED} AS base\nfrom BASE AS build\nFROM scratch"
        self.assertEqual(list(problems(source)), [])

    def test_platform_continuation_and_pinned_arg(self):
        source = f"# escape=`\nARG BASE='{PINNED}'\nFROM --platform=linux/amd64 `\n  ${{BASE}} AS build"
        self.assertEqual(list(problems(source)), [])

    def test_dockerfile_heredoc(self):
        for command in ("RUN", "ONBUILD RUN"):
            with self.subTest(command=command):
                source = (
                    f"FROM {PINNED}\n{command} <<-'EOF'\n"
                    "FROM example:latest\n\tEOF\nFROM example:latest"
                )
                self.assertEqual([line for line, _ in problems(source)], [5])

    def test_mutable_and_unresolved_bases(self):
        cases = [
            ("FROM example:latest", 1),
            ("FR\\\nOM example:latest", 1),
            ("FROM example@sha256:abcd", 1),
            ("FROM future\nFROM scratch AS future", 1),
            ("ARG BASE=example:latest\nFROM $BASE", 2),
            ("ARG BASE\nFROM ${BASE}", 2),
            (f"ARG BASE={PINNED}\nARG BASE=\nFROM $BASE", 3),
            (f"FROM {PINNED}\nARG BASE={PINNED}\nFROM $BASE", 3),
            (f"ARG NAME=example\nFROM ${{NAME}}@sha256:{'a' * 64}", 2),
        ]
        for source, expected_line in cases:
            with self.subTest(source=source):
                self.assertEqual([line for line, _ in problems(source)], [expected_line])

    def test_cli_checks_dockerfile_name_variants(self):
        script = Path(__file__).with_name("check_pinned_bases.py")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "-q", root], check=True)
            for name in ("Dockerfile-build", "runtime.Dockerfile", "runtime.Dockerfile.test"):
                (root / name).write_text(f"FROM {PINNED}\n", encoding="utf-8")
                subprocess.run(["git", "-C", root, "add", name], check=True)
            command = [sys.executable, script, root]
            result = subprocess.run(command, capture_output=True, text=True, check=True)
            self.assertIn("Checked 3 Dockerfiles", result.stdout)
            for name in ("Dockerfile-build", "runtime.Dockerfile", "runtime.Dockerfile.test"):
                with self.subTest(name=name):
                    (root / name).write_text("FROM example:latest\n", encoding="utf-8")
                    result = subprocess.run(command, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(f"{name}:1:", result.stderr)
                    (root / name).write_text(f"FROM {PINNED}\n", encoding="utf-8")
