import importlib.util
import json
import os
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
OPERATIONS = ROOT / "scripts/operations"


def load(name):
    spec = importlib.util.spec_from_file_location(name, OPERATIONS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class CloudflareToolTests(unittest.TestCase):
    def test_api_response_files_are_removed_after_subshell_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            raw = root / "tmp"
            raw.mkdir()
            curl = root / "mock-curl"
            curl.write_text(
                '#!/usr/bin/env python3\n'
                'import sys\n'
                'from pathlib import Path\n'
                'Path(sys.argv[sys.argv.index("--output") + 1]).write_text("{}")\n'
                'print("503", end="")\n'
            )
            curl.chmod(0o700)
            result = subprocess.run(
                ["bash", str(OPERATIONS / "cloudflare-oteryn-endpoints.sh"), "audit"],
                env={
                    **os.environ,
                    "TMPDIR": str(raw),
                    "CLOUDFLARE_CURL_BIN": str(curl),
                    "CLOUDFLARE_API_TOKEN": "fixture",
                    "CLOUDFLARE_ACCOUNT_ID": "a" * 32,
                    "CLOUDFLARE_ZONE_ID": "b" * 32,
                    "CLOUDFLARE_TUNNEL_ID": "00000000-0000-4000-8000-000000000000",
                },
                capture_output=True, text=True,
            )
            self.assertNotEqual(0, result.returncode)
            self.assertIn("HTTP 503", result.stderr)
            self.assertEqual([], list(raw.iterdir()))

    def test_account_token_verification_is_scoped_to_configured_account(self):
        for name, error in (
            ("cloudflare-oteryn-public-edge-repair", "RepairError"),
            ("cloudflare-oteryn-hsts-stage1", "HstsError"),
        ):
            with self.subTest(name=name):
                module = load(name)
                account = "a" * 32
                module.TOKEN = "cfat_"
                module.ACCOUNT = account
                with mock.patch.object(module, "api", return_value={"result": {"status": "active"}}) as api:
                    module.verify_token()
                    api.assert_called_once_with("GET", f"/accounts/{account}/tokens/verify")
                    api.reset_mock()
                    module.ACCOUNT = ""
                    with self.assertRaisesRegex(getattr(module, error), "invalid CLOUDFLARE_ACCOUNT_ID"):
                        module.verify_token()
                    api.assert_not_called()

    def test_committed_bot_disable_with_lost_response_restores_baseline(self):
        repair = load("cloudflare-oteryn-public-edge-repair")
        repair.CONFIRMATION = repair.APPLY_CONFIRMATION
        state = {
            "repairs": [{"id": "fixture"}], "repair_first": True,
            "desired_state": False, "bot": {"fight_mode": True},
        }

        def set_mode(value):
            state["bot"]["fight_mode"] = value
            if not value:
                raise repair.RepairError("response timed out")

        with mock.patch.multiple(
            repair,
            inspect_state=mock.Mock(return_value=state),
            require_unambiguous=mock.Mock(),
            set_fight_mode=mock.Mock(side_effect=set_mode),
            get_bot=mock.Mock(return_value=state["bot"]),
        ):
            with self.assertRaisesRegex(repair.RepairError, "bot_restored"):
                repair.apply()
            repair.get_bot.assert_called_once()
        self.assertIs(state["bot"]["fight_mode"], True)

    def test_http_probe_never_leaves_raw_output_in_evidence_directory(self):
        validation = load("oteryn-public-edge-validation")

        def run(command, timeout):
            headers = Path(command[command.index("-D") + 1])
            headers.write_text("HTTP/2 200\nSet-Cookie: fixture\nContent-Type: text/html\n\n")
            body = Path(command[command.index("-o") + 1])
            body.write_bytes(b"<form>response fixture</form>")
            return {"stdout": "200\n\n\n0\n", "stderr": "", "returncode": 0}

        with tempfile.TemporaryDirectory() as directory:
            validation.OUT = Path(directory)
            with mock.patch.object(validation, "run", side_effect=run):
                result = validation.http_observation(f"https://{validation.WWW}/", user_agent="fixture")
            self.assertEqual([], list(validation.OUT.iterdir()))
        self.assertEqual({"content-type": "text/html"}, result["headers"])
        self.assertTrue(result["body"]["contains_html_form"])

    def test_unfollowed_browser_redirect_fails_acceptance(self):
        validation = load("oteryn-public-edge-validation")
        evidence = json.loads(Path(__file__).with_name("oteryn-public-edge-validation").joinpath(
            "pass-fixture.json"
        ).read_text())
        evidence["requests"]["www_browser_register"]["http_code"] = 302
        evidence["requests"]["www_browser_register"]["redirect_url"] = f"https://{validation.WWW}/other"
        result = validation.classify(evidence)
        self.assertIn("www_browser_public", result["failed_required_checks"])

    def test_browser_follows_only_canonical_route_to_terminal_status(self):
        validation = load("oteryn-public-edge-validation")
        url = f"https://{validation.WWW}/login"
        redirect = {"http_code": 302, "returncode": 0, "redirect_url": url + "?locale=en"}
        terminal = {"http_code": 200, "returncode": 0, "redirect_url": None}
        with mock.patch.object(validation, "http_observation", side_effect=[redirect, terminal]) as probe:
            self.assertIs(terminal, validation.browser_observation(url))
            self.assertEqual([url, redirect["redirect_url"]], [call.args[0] for call in probe.call_args_list])
        redirect["redirect_url"] = f"https://{validation.GATEWAY}/login"
        with mock.patch.object(validation, "http_observation", return_value=redirect) as probe:
            self.assertIs(redirect, validation.browser_observation(url))
            probe.assert_called_once()

    def test_browser_follows_localized_portal_routes(self):
        validation = load("oteryn-public-edge-validation")
        origin = f"https://{validation.WWW}"
        terminal = {"http_code": 200, "returncode": 0, "redirect_url": None}
        for path, localized in (
            ("/", "/pl"),
            ("/login?locale=en", "/en/login"),
            ("/register", "/pl/register"),
            ("/forgot-password", "/en/forgot-password"),
            ("/news", "/pl/news"),
            ("/highscores", "/pl/rankings/level"),
        ):
            with self.subTest(path=path, localized=localized):
                redirect = {"http_code": 301, "returncode": 0, "redirect_url": origin + localized}
                with mock.patch.object(validation, "http_observation", side_effect=[redirect, terminal]) as probe:
                    self.assertIs(terminal, validation.browser_observation(origin + path))
                    self.assertEqual([origin + path, origin + localized], [call.args[0] for call in probe.call_args_list])

    def test_browser_rejects_redirects_outside_the_probe_route_or_origin(self):
        validation = load("oteryn-public-edge-validation")
        origin = f"https://{validation.WWW}"
        for target in (
            f"{origin}/pl/news",
            f"{origin}/pl/highscores",
            f"{origin}/de/rankings/level",
            f"https://{validation.GATEWAY}/pl/rankings/level",
            f"http://{validation.WWW}/pl/rankings/level",
            f"{origin}:444/pl/rankings/level",
            f"https://viewer@{validation.WWW}/pl/rankings/level",
        ):
            with self.subTest(target=target):
                redirect = {"http_code": 301, "returncode": 0, "redirect_url": target}
                with mock.patch.object(validation, "http_observation", return_value=redirect) as probe:
                    self.assertIs(redirect, validation.browser_observation(origin + "/highscores"))
                    probe.assert_called_once()


class NativeProtocolFixtureTests(unittest.TestCase):
    def test_native_selection_rejects_inconsistent_transport(self):
        read_text = Path.read_text

        def read_with_selection_mismatch(path, *args, **kwargs):
            text = read_text(path, *args, **kwargs)
            if path.name == "gateway-selection.json":
                data = json.loads(text)
                data["gameplay_selection"]["transport"] = "unexpected"
                return json.dumps(data)
            return text

        with mock.patch.object(Path, "read_text", read_with_selection_mismatch):
            with self.assertRaisesRegex(SystemExit, "fixture selection"):
                runpy.run_path(str(ROOT / "scripts/validate_native_protocol_contract.py"))


if __name__ == "__main__":
    unittest.main()
