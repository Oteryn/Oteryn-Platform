import json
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
    def test_checked_inventory_keeps_both_enforcement_confirmation_registrations(self):
        script = Path(generate.__file__).resolve()
        subprocess.run([sys.executable, str(script), "--check"], check=True)

        generated = json.loads(script.with_name("forms.json").read_text())
        [route] = [
            row for row in generated["routes"]
            if row["method"] == "POST" and row["route"] == "/{lang}/admin/moderation/enforcement/confirm"
        ]
        registrations = []
        for entry in route["sources"]:
            path, line = entry["source"].rsplit(":", 1)
            self.assertEqual(path, "crates/identity/src/staff_confirmation_http.rs")
            self.assertEqual(entry["handler"], "sudo")
            lines = (generate.PORTAL / path).read_text().splitlines()
            registrations.append(lines[int(line) - 1].strip())

        self.assertCountEqual(registrations, [
            '.route(&target.sudo_path("pl"), get(show_sudo).post(sudo))',
            '.route(&target.sudo_path("en"), get(show_sudo).post(sudo)),',
        ])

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

fn production() {
    let router = Router::new().route("/production", post(save));
    let form = r#"<form method="post" action="/production"></form>"#;
}
""")
            with patch.object(generate, "PORTAL", portal):
                generated = inventory()

        [form] = generated["forms"]
        self.assertEqual(form["action"], "/production")
        self.assertEqual(form["source"], "crates/example/src/lib.rs:11")
        self.assertEqual(generated["routes"], [{
            "method": "POST",
            "route": "/production",
            "sources": [{"source": "crates/example/src/lib.rs:10", "handler": "save"}],
        }])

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


    def test_support_forms_resolve_by_area(self):
        generated = inventory()
        routes = {(row["method"], row["route"]) for row in generated["routes"]}
        by_action = {}
        for form in generated["forms"]:
            if not form["source"].startswith("crates/admin/src/support_web.rs:"):
                continue
            [action] = [item["value"] for item in form["submits"] if item.get("name") == "action"]
            [path] = form["actionVariants"]
            self.assertIn(("POST", path), routes)
            by_action[action] = form

        expected = {
            "/admin/support/tickets/{id}": {"reply", "ticket_status", "assign_ticket"},
            "/admin/moderation/reports/{id}": {"moderate", "verify_report_target", "link_sanction"},
            "/admin/moderation/enforcement/{id}": {
                "approve_sanction", "sanction", "character_sanction", "appeal", "issue_game_sanction",
                "apply_sanction", "revoke_sanction",
            },
        }
        self.assertEqual(set(by_action), set().union(*expected.values()))
        for path, actions in expected.items():
            self.assertEqual({op for op, form in by_action.items() if form["actionVariants"] == [path]}, actions)
        self.assertIn({"name": "status", "value": "closed"}, by_action["moderate"]["submits"])
        self.assertIn("character_id", by_action["character_sanction"]["fields"])
        self.assertIn("duration_hours", by_action["apply_sanction"]["fields"])
        self.assertIn("target", by_action["apply_sanction"]["fields"])
        self.assertIn("public_reason", by_action["revoke_sanction"]["fields"])
        self.assertNotIn("target", by_action["revoke_sanction"]["fields"])
        self.assertIn({"name": "profile", "value": "JAIL"}, by_action["issue_game_sanction"]["submits"])


if __name__ == "__main__":
    unittest.main()
