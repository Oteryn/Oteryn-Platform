"""Regression coverage for the documented source inventory command."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class InventoryTest(unittest.TestCase):
    def scan_inventory(self):
        root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            (fixture / "e2e").mkdir()
            shutil.copy(root / "e2e/inventory.py", fixture / "e2e")
            (fixture / "e2e/mutation").symlink_to(root / "e2e/mutation", target_is_directory=True)
            for source in ("bin", "crates"):
                (fixture / source).symlink_to(root / source, target_is_directory=True)
            result = subprocess.run(
                [sys.executable, "e2e/inventory.py"], cwd=fixture,
                capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            inventory = json.loads((fixture / "e2e/inventory.json").read_text())
            return inventory, (fixture / "e2e/COVERAGE.md").read_text()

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
