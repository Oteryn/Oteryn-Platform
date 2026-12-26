from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

if __package__:
    from . import generate
    from .generate import TAG, attributes, inventory
else:
    import generate
    from generate import TAG, attributes, inventory


class InventoryTest(unittest.TestCase):
    def test_inventory_excludes_inline_test_forms_and_routes(self):
        with TemporaryDirectory() as temp:
            portal = Path(temp)
            source = portal / "crates/example/src/lib.rs"
            source.parent.mkdir(parents=True)
            source.write_text("""\
#[cfg(test)]
mod fixtures {
    fn test_only() {
        let router = Router::new().route("/test-only", post(save));
        let form = r#"<form method="post" action="/test-only"></form>"#;
    }
}

#[cfg(test)]
mod tests {
    fn test_only() {
        let router = Router::new().route("/another-test", post(save));
    }
}

fn production() {
    let router = Router::new().route("/production", post(save));
    let form = r#"<form method="post" action="/production"></form>"#;
}
""")
            with patch.object(generate, "PORTAL", portal):
                generated = inventory()

        [form] = generated["forms"]
        self.assertEqual(form["action"], "/production")
        self.assertEqual(form["source"], "crates/example/src/lib.rs:18")
        self.assertEqual(generated["routes"], [{
            "method": "POST",
            "route": "/production",
            "sources": [{"source": "crates/example/src/lib.rs:17", "handler": "save"}],
        }])

    def test_checked_in_form_inventories_match_source(self):
        for script in ("mutation/generate.py", "ledger/forms.py"):
            with self.subTest(script=script):
                result = subprocess.run(
                    [sys.executable, script, "--check"],
                    cwd=Path(__file__).resolve().parents[1],
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_template_delimiters_keep_quoted_attributes_together(self):
        match = TAG.search(
            """<form method="post" action="{% if a > b %}/{{ path("en") }}{% endif %}">"""
        )
        self.assertIsNotNone(match)
        self.assertEqual(attributes(match[2]), {
            "method": "post",
            "action": '{% if a > b %}/{{ path("en") }}{% endif %}',
        })

    def test_overlapping_delimiters_do_not_cause_backtracking(self):
        repetitions = 3001
        examples = {
            "tag quotes": "<form " + '""' * repetitions,
            "tag statements": "<form {%" + "%}}{{%" * repetitions,
            "tag expressions": "<form {{" + "}}}}{{{{" * repetitions,
            "attribute expressions": '-="{{{{' + "}}}}{{{{" * repetitions,
            "attribute nested delimiters": '-="' + "{{%%}}" * repetitions,
            "attribute mixed delimiters": '-="{{%' + "%}}{{%" * repetitions,
        }
        # Time the match after interpreter startup and input transfer. Keep a
        # separate child deadline to bound a stalled matcher.
        script = """
import sys
from time import perf_counter
from generate import TAG, ATTRIBUTE

value = sys.stdin.read()
started = perf_counter()
if sys.argv[1] == "TAG.search":
    TAG.search(value)
else:
    list(ATTRIBUTE.finditer(value))
print(perf_counter() - started)
"""
        for name, value in examples.items():
            for match in ("TAG.search", "ATTRIBUTE.finditer"):
                with self.subTest(example=name, matcher=match):
                    result = subprocess.run(
                        [sys.executable, "-B", "-c", script, match],
                        cwd=Path(__file__).resolve().parent,
                        input=value, text=True, capture_output=True, check=True, timeout=5,
                    )
                    self.assertLess(float(result.stdout), 1)

    def test_recovery_key_form_resolves_all_rendered_modes(self):
        generated = inventory()
        [form] = [
            form for form in generated["forms"]
            if form["source"].startswith("crates/identity/src/recovery_key_http.rs:")
        ]
        self.assertEqual(form["actionVariants"], [
            "/{{ context.language }}/account/recovery-key",
            "/{{ context.language }}/recovery-key",
            "/{{ context.language }}/account/recovery-key/confirm",
        ])

        routes = {(row["method"], row["route"]) for row in generated["routes"]}
        for action in form["actionVariants"]:
            with self.subTest(action=action):
                self.assertIn(("POST", action.replace("{{ context.language }}", "{lang}")), routes)


    def test_email_change_forms_resolve_to_registered_routes(self):
        generated = inventory()
        forms = {
            form["action"]: form for form in generated["forms"]
            if form["source"].startswith("templates/identity/email_change.html:")
        }
        suffixes = (
            "/account/security/email", "/email-change/recover",
            "/email-change/confirm/{token}", "/email-change/revert/{token}",
        )
        expected = {prefix + suffix for prefix in ("", "/{lang}") for suffix in suffixes}
        self.assertEqual(set(forms[""]["actionVariants"]), expected)
        manage = "/{{ lang }}/account/security/email/manage"
        self.assertEqual(
            {submit["value"] for submit in forms[manage]["submits"] if submit.get("name") == "action"},
            {"cancel", "remove_backup"},
        )
        routes = {row["route"] for row in generated["routes"] if row["method"] == "POST"}
        self.assertLessEqual(expected | {manage.replace("{{ lang }}", "{lang}"),
                                        "/admin/console/sanctions/confirm"}, routes)

    def test_support_forms_resolve_by_area(self):
        generated = inventory()
        routes = {(row["method"], row["route"]) for row in generated["routes"]}
        by_action = {}
        step_up = None
        for form in generated["forms"]:
            if not form["source"].startswith("crates/admin/src/support_web.rs:"):
                continue
            if form["action"] == "{}/{}/step-up":
                # The appeal step-up form verifies a code and carries no action.
                self.assertEqual(form["actionVariants"], ["/admin/moderation/enforcement/{id}/step-up"])
                self.assertIn(("POST", form["actionVariants"][0]), routes)
                self.assertEqual(form["fields"], ["_csrf", "code"])
                step_up = form
                continue
            [action] = [item["value"] for item in form["submits"] if item.get("name") == "action"]
            [path] = form["actionVariants"]
            self.assertIn(("POST", path), routes)
            by_action[action] = form

        expected = {
            "/admin/support/tickets/{id}": {"reply", "ticket_status", "ticket_priority", "assign_ticket"},
            "/admin/moderation/reports/{id}": {"moderate", "verify_report_target", "link_sanction"},
            "/admin/moderation/enforcement/{id}": {
                "approve_sanction", "sanction", "character_sanction", "appeal", "issue_game_sanction",
                "apply_sanction", "revoke_sanction", "revoke_character_sanction", "withdraw_sanction",
            },
        }
        self.assertTrue(step_up)
        self.assertEqual(set(by_action), set().union(*expected.values()))
        for path, actions in expected.items():
            self.assertEqual({op for op, form in by_action.items() if form["actionVariants"] == [path]}, actions)
        self.assertIn({"name": "status", "value": "closed"}, by_action["moderate"]["submits"])
        self.assertEqual(
            [item["value"] for item in by_action["appeal"]["submits"] if item.get("name") == "appeal_status"],
            ["reviewing", "accepted", "rejected"],
        )
        self.assertIn("character_id", by_action["character_sanction"]["fields"])
        self.assertIn("duration_hours", by_action["apply_sanction"]["fields"])
        self.assertIn("target", by_action["apply_sanction"]["fields"])
        self.assertIn("public_reason", by_action["revoke_sanction"]["fields"])
        self.assertNotIn("target", by_action["revoke_sanction"]["fields"])
        self.assertIn({"name": "profile", "value": "JAIL"}, by_action["issue_game_sanction"]["submits"])

    def test_clear_moderator_notes_belongs_only_to_report_moderation(self):
        forms = [
            form for form in inventory()["forms"]
            if "clear_moderator_notes" in form["fields"]
        ]
        self.assertEqual(len(forms), 1, "expected exactly one form with the clear-notes checkbox")
        [form] = forms
        self.assertEqual(form["actionVariants"], ["/admin/moderation/reports/{id}"])
        self.assertIn({"name": "action", "value": "moderate"}, form["submits"])
        self.assertIn({"name": "status", "value": "closed"}, form["submits"])


    def assert_staff_confirmation(self, suffix, grants):
        [row] = [row for row in inventory()["routes"] if row["route"].endswith(suffix)]
        self.assertEqual((row["method"], row["route"]), ("POST", f"/{{lang}}{suffix}"))
        self.assertEqual(len(row["sources"]), 2)
        locales = []
        for source in row["sources"]:
            self.assertEqual(source["handler"], "sudo")
            self.assertEqual(source["guard"], {"kind": "staff", "all": grants})
            file, line = source["source"].rsplit(":", 1)
            self.assertEqual(file, "crates/identity/src/staff_confirmation_http.rs")
            lines = (Path(__file__).resolve().parents[2] / file).read_text().splitlines()
            registration = "\n".join(lines[int(line) - 1:int(line) + 1])
            locales.append(registration.split('"/', 1)[1].split("/", 1)[0])
        self.assertCountEqual(locales, ["pl", "en"])

    def test_staff_roles_confirmation_writes_keep_both_grant_guarded_registrations(self):
        self.assert_staff_confirmation("/admin/roles/confirm", ["admin.access", "admin.roles.grant"])

    def test_game_sanction_confirmation_writes_keep_both_issuance_guarded_registrations(self):
        self.assert_staff_confirmation("/admin/moderation/enforcement/confirm", [
            "admin.access", "support.enforcement.manage", "game.sanction.read", "game.sanction.enforce",
        ])


if __name__ == "__main__":
    unittest.main()
