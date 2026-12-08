"""Regression coverage for the documented source inventory command."""
from contextlib import contextmanager
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class InventoryTest(unittest.TestCase):
    @contextmanager
    def fixture(self):
        root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            (fixture / "e2e").mkdir()
            shutil.copy(root / "e2e/inventory.py", fixture / "e2e")
            (fixture / "e2e/mutation").symlink_to(root / "e2e/mutation", target_is_directory=True)
            for source in ("bin", "crates"):
                (fixture / source).symlink_to(root / source, target_is_directory=True)
            yield fixture

    def run_inventory(self, fixture, *args):
        return subprocess.run(
            [sys.executable, "-B", "e2e/inventory.py", *args], cwd=fixture,
            capture_output=True, text=True,
        )

    def scan_inventory(self):
        with self.fixture() as fixture:
            result = self.run_inventory(fixture)
            self.assertEqual(result.returncode, 0, result.stderr)
            inventory = json.loads((fixture / "e2e/inventory.json").read_text())
            return inventory, (fixture / "e2e/COVERAGE.md").read_text()

    def test_check_detects_drift_without_writing(self):
        with self.fixture() as fixture:
            generated = self.run_inventory(fixture)
            self.assertEqual(generated.returncode, 0, generated.stderr)
            paths = [fixture / "e2e" / name for name in ("inventory.json", "COVERAGE.md")]
            snapshots = {path: path.read_bytes() for path in paths}
            for path in paths:
                with self.subTest(artifact=path.name):
                    stale = snapshots[path] + b"\n"
                    path.write_bytes(stale)
                    checked = self.run_inventory(fixture, "--check")
                    self.assertEqual(checked.returncode, 1, checked.stderr)
                    self.assertIn(path.name, checked.stderr)
                    self.assertEqual(path.read_bytes(), stale)
                    path.write_bytes(snapshots[path])

            missing = paths[1]
            missing.unlink()
            checked = self.run_inventory(fixture, "--check")
            self.assertEqual(checked.returncode, 1, checked.stderr)
            self.assertIn(missing.name, checked.stderr)
            self.assertFalse(missing.exists())
            missing.write_bytes(snapshots[missing])

            timestamps = {path: path.stat().st_mtime_ns for path in paths}
            checked = self.run_inventory(fixture, "--check")
            self.assertEqual(checked.returncode, 0, checked.stderr)
            self.assertEqual({path: path.read_bytes() for path in paths}, snapshots)
            self.assertEqual({path: path.stat().st_mtime_ns for path in paths}, timestamps)

    def test_keeps_methods_on_bound_routers(self):
        inventory, _ = self.scan_inventory()
        methods = {(row["crate"], row["route"]): row["methods"] for row in inventory["routes"]}
        for crate, route in (
            ("web", "/register"),
            ("web", "/{lang}/register"),
            ("identity", "/{lang}/forgot-password"),
        ):
            with self.subTest(route=route):
                self.assertEqual(methods[crate, route], ["GET", "POST"])

    def test_resolves_formatted_route_paths(self):
        inventory, _ = self.scan_inventory()
        methods = {(row["crate"], row["route"]): row["methods"] for row in inventory["routes"]}
        for prefix in ("", "/{lang}"):
            for endpoint in ("/mfa/disable", "/mfa/oauth"):
                with self.subTest(route=prefix + endpoint):
                    self.assertEqual(methods["identity", prefix + endpoint], ["GET", "POST"])
        for action in ("confirm", "revert"):
            self.assertEqual(methods["web", f"/email-change/{action}/{{token}}"], ["GET"])
        for _, route in methods:
            self.assertTrue(route.startswith("/") and not route.startswith("//"), route)

    def test_documents_dynamic_identity_navigation(self):
        inventory, coverage = self.scan_inventory()
        identity = {
            row["section"]: (row["label"], row["path"])
            for row in inventory["sections"] if row["crate"] == "identity"
        }
        for section, label, path in (
            ("account-security", "shell-account-security", "password/change"),
            ("account-mfa", "shell-account-mfa", "mfa"),
            ("account-remembered-devices", "shell-account-remembered-devices", "mfa#remembered-devices"),
            ("account-email-change", "shell-account-email-change", "account/security/email"),
            ("account-passkeys", "shell-account-passkeys", "account/passkeys/manage"),
            ("account-sessions", "shell-account-sessions", "account/sessions"),
            ("account-privacy", "shell-account-privacy", "account/privacy"),
            ("account-closure", "shell-account-closure", "account/privacy/delete"),
            ("account-export", "shell-account-export-start", "account/privacy/export?start=true"),
            ("account-export-confirmation", "shell-account-export", "account/privacy/export"),
        ):
            self.assertEqual(identity[section], (label, path))
        self.assertIn("| account-export | `account/privacy/export?start=true`", coverage)
        self.assertIn("| account-closure | `account/privacy/delete`", coverage)


if __name__ == "__main__":
    unittest.main()
