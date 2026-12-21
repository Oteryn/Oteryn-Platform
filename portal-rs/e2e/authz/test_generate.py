import json
import subprocess
import unittest

from generate import handlers, inventory, role_catalog, sources
from matrix_cases import EXPECTATIONS, catalogue_reads, cells, existing_cells, expectation_rows, generate_cases


class AuthorizationInventory(unittest.TestCase):
    def test_registration_requires_every_catalogue_actor_even_with_boundary_probe(self):
        route = {
            "listener": "public", "method": "POST", "path": "/new-resource",
            "registrations": [{"source": "crates/web/src/lib.rs:1", "guard": {"kind": "logged-in"}}],
        }
        snapshot = {"roles": {"support": ["admin.access"], "new_role": []}, "routes": [route]}
        key = ("public", "POST", "/new-resource")
        probes = {(*key, None): {"browser-boundaries"}}
        covered = existing_cells(snapshot, probes)
        self.assertEqual(cells(snapshot) - covered,
                         {("support", *key), ("new_role", *key), ("other-owner", *key)})
        self.assertEqual(generate_cases(snapshot, covered), [])

    def test_additional_checks_follow_the_route_runner_inheritance(self):
        probe = {
            "route": "/probe", "actor": "anonymous", "method": "GET", "status": 404,
            "journey": {
                "spec": "a.spec.mjs", "case": "journey", "actor": "support", "method": "POST", "status": 303,
                "additionalChecks": [
                    {"method": "GET", "status": 200},
                    {"actor": "player", "method": "GET", "status": 403},
                ],
            },
            "additionalChecks": [{"actor": "player", "method": "GET", "status": 403}],
        }
        self.assertEqual(
            [(row["actor"], row["method"], row["status"], row.get("spec")) for row in expectation_rows(probe)],
            [
                ("anonymous", "GET", 404, None), ("player", "GET", 403, None),
                ("support", "POST", 303, "a.spec.mjs"), ("support", "GET", 200, "a.spec.mjs"),
                ("player", "GET", 403, "a.spec.mjs"),
            ],
        )
        # A journey response depends on its fixture. Only the route probe is a raw request.
        self.assertEqual(catalogue_reads([probe]), {("/probe", "player"): {(403, 0)}})
        with self.assertRaisesRegex(ValueError, "no actor: /probe GET"):
            list(expectation_rows({**probe, "additionalChecks": [{"method": "GET", "status": 200}]}))

    def test_expansion_matches_the_route_runner(self):
        rows = [row for record in json.loads(EXPECTATIONS.read_text()) for row in expectation_rows(record)]
        script = (
            "import { routeRows } from './matrix.mjs';"
            "console.log(JSON.stringify(routeRows.map(({ actor, method, status, spec }) => "
            "({ actor, method, status, spec }))))"
        )
        runner = json.loads(subprocess.run(
            ["node", "--input-type=module", "-e", script], cwd=EXPECTATIONS.parent,
            check=True, capture_output=True, text=True,
        ).stdout)
        fields = ("actor", "method", "status", "spec")
        self.assertEqual([{key: row[key] for key in fields if key in row} for row in rows], runner)

    def test_coin_wire_methods_follow_the_path_table(self):
        _, permissions = role_catalog()
        prefix = "/internal/v1/coins/"
        methods = {}
        for row in inventory(dict(sources()), permissions):
            if row["path"].startswith(prefix):
                methods.setdefault(row["path"].removeprefix(prefix), set()).add(row["method"])
        reads = {"operations/{operation_id}", "accounts/{account_id}/balance", "accounts/{account_id}/history"}
        writes = {"transfers", "market/offers", "market/settlements", "market/cancellations"}
        self.assertEqual(methods, {
            **{path: {"GET", "HEAD"} for path in reads}, **{path: {"POST"} for path in writes},
        })

    def test_inventory_keeps_only_registrations_mounted_outside_tests(self):
        files = dict(sources())
        # Declared under cfg(test), with no other declaration.
        self.assertNotIn("crates/admin/src/data_browser/postgres.rs", files)
        # Its own crate declares it under cfg(test), and the portal binary mounts it.
        self.assertIn("crates/identity/src/export_http.rs", files)

        _, permissions = role_catalog()
        rows = inventory(files, permissions)
        routes = {(row["listener"], row["method"], row["path"]) for row in rows}
        self.assertNotIn(("public", "GET", "/bootstrap"), routes)
        self.assertIn(("public", "GET", "/en/account/privacy/export"), routes)
        # A nested constant path keeps the prefix of its nest call.
        self.assertIn(("internal", "POST", "/internal/v1/admin-control/delivery-dispositions"), routes)
        self.assertNotIn(("public", "POST", "/delivery-dispositions"), routes)
        # Only the paused mail links answer every method. Page aliases answer GET and HEAD.
        redirects = {}
        for row in rows:
            for item in row["registrations"]:
                if item["source"].startswith("crates/web/src/redirects.rs:"):
                    redirects.setdefault(row["path"], set()).add(row["method"])
        self.assertEqual(
            {path for path, methods in redirects.items() if methods != {"GET", "HEAD"}},
            {"/email-change/confirm/{token}", "/email-change/revert/{token}"},
        )
        self.assertIn("/legal/terms", redirects)

    def test_block_and_direct_permission_arms_are_catalogued(self):
        roles, permissions = role_catalog()
        platform_admin = roles["platform_admin"]
        for name, key in (
            ("EditPlayerEmail", "players.account.edit.email"),
            ("EditPlayerPublicAccountAssociation", "players.account.edit.public-account-association"),
            ("EditPlayerCharacterProfilesHidden", "players.account.edit.character-profiles-hidden"),
        ):
            with self.subTest(name=name):
                self.assertEqual(permissions[name], key)
                self.assertIn(key, platform_admin)

    def test_router_methods_exclude_calls_inside_handlers(self):
        self.assertEqual(handlers('post(move |req| { req.headers().get("x"); })'), {"post": "post"})
        self.assertEqual(handlers("oteryn_web::html::get(page)"), {"get": "get", "head": "get"})

    def test_inventory_uses_merged_route_boundaries(self):
        _, permissions = role_catalog()
        routes = {
            (row["method"], row["path"]): row["registrations"][0]["guard"]
            for row in inventory(dict(sources()), permissions)
        }
        self.assertEqual(
            routes["GET", "/admin/registration-policy"]["all"],
            ["admin.access", permissions["ViewRegistrationPolicy"]],
        )
        self.assertEqual(
            routes["POST", "/admin/moderation/reports/{id}"]["any"],
            [permissions["ReviewSupportReports"], permissions["ManageSupportReports"]],
        )
        approval = routes["POST", "/admin/commerce/approvals/{id}"]["actions"]
        self.assertEqual(approval["refund-coins"], permissions["ReconcilePayments"])
        self.assertEqual(routes["POST", "/internal/v2/coins/intents"], {"kind": "mtls"})
        self.assertNotIn(("GET", "/internal/v2/coins/intents"), routes)

    def test_adm3_console_routes_declare_staff_grants_and_implicit_head(self):
        _, permissions = role_catalog()
        files = {
            path: contents for path, contents in sources()
            if path in {
                f"crates/admin/src/console/{name}.rs"
                for name in ("alert_triage", "economy_query_charts", "log_search", "node_telemetry", "world_daily")
            }
        }
        rows = inventory(files, permissions)
        registrations = {(row["path"], row["method"]): row["registrations"][0] for row in rows}
        for path, grants in (
            ("/console/monitoring/nodes", ["game.node.read", "game.ops.read"]),
            ("/console/monitoring/logs", ["game.ops.logs.read"]),
            ("/console/monitoring/logs.js", ["game.ops.logs.read"]),
            ("/console/monitoring/alerts", ["game.ops.read"]),
            ("/console/analytics/query-charts", ["game.analytics.read"]),
            ("/console/worlds/daily", ["game.world.read"]),
        ):
            for method in ("GET", "HEAD"):
                row = registrations[path, method]
                self.assertEqual(row["guard"], {"kind": "staff", "all": ["admin.access", *grants]})
                if method == "HEAD":
                    self.assertEqual(row["implicitFrom"], "GET")
        self.assertEqual(
            registrations["/console/monitoring/alerts/ack", "POST"]["guard"],
            {"kind": "staff", "all": ["admin.access", "game.ops.read", "game.ops.write"]},
        )

    def test_economy_reads_require_platform_analytics(self):
        _, permissions = role_catalog()
        routes = {
            (row["method"], row["path"]): row["registrations"][0]["guard"]
            for row in inventory(dict(sources()), permissions)
            if row["listener"] == "public"
        }
        for method in ("GET", "HEAD"):
            for path in ("/admin/analytics/economy", "/admin/analytics/economy/data"):
                with self.subTest(method=method, path=path):
                    self.assertEqual(
                        routes[method, path],
                        {"kind": "staff", "all": ["admin.access", "admin.analytics.view"]},
                    )
            with self.subTest(method=method, path="/admin/analytics"):
                self.assertEqual(
                    routes[method, "/admin/analytics"],
                    {
                        "kind": "staff",
                        "all": ["admin.access"],
                        "anyAll": [["admin.analytics.view"], ["game.analytics.read", "game.analytics.player"]],
                    },
                )

    def test_listener_and_guard_are_independent(self):
        _, permissions = role_catalog()
        routes = {
            (row["listener"], row["method"], row["path"]): row["registrations"][0]
            for row in inventory(dict(sources()), permissions)
        }
        for path, permission in (
            ("/admin/account-closure", "ViewAudit"),
            ("/admin/announcements/{id}/revisions", "ManagePortalAnnouncements"),
        ):
            self.assertEqual(
                routes["public", "GET", path]["guard"],
                {"kind": "staff", "all": ["admin.access", permissions[permission]]},
            )
        self.assertEqual(
            routes["public", "GET", "/account/security/native-devices"]["guard"],
            {"kind": "logged-in"},
        )
        self.assertIn(("admission", "GET", "/release/health"), routes)
        self.assertNotIn(("public", "GET", "/release/health"), routes)
        metrics = routes["public", "GET", "/metrics"]
        self.assertEqual(metrics["guard"], {"kind": "bearer"})
        self.assertEqual(metrics["profile"], "metrics-token")
        self.assertIn(("public", "GET", "/en/download/windows"), routes)
        self.assertNotIn(("public", "GET", "/en/download/{platform}"), routes)

    def assert_staff_confirmation(self, suffix, grants):
        _, permissions = role_catalog()
        rows = [
            (row["listener"], row["method"], row["path"], registration["guard"],
             registration.get("implicitFrom"))
            for row in inventory(dict(sources()), permissions)
            for registration in row["registrations"]
            if row["path"].endswith(suffix)
        ]
        self.assertCountEqual(rows, [
            ("public", method, f"/{lang}{suffix}", {"kind": "staff", "all": grants}, implicit)
            for lang in ("pl", "en")
            for method, implicit in (("GET", None), ("HEAD", "GET"), ("POST", None))
        ])

    def test_staff_roles_confirmation_uses_role_grant_in_both_locales(self):
        self.assert_staff_confirmation("/admin/roles/confirm", ["admin.access", "admin.roles.grant"])

    def test_game_sanction_confirmation_uses_all_issuance_grants_in_both_locales(self):
        self.assert_staff_confirmation("/admin/moderation/enforcement/confirm", [
            "admin.access", "support.enforcement.manage", "game.sanction.read", "game.sanction.enforce",
        ])


if __name__ == "__main__":
    unittest.main()
