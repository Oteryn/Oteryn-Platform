import json
import re
import subprocess
import unittest
from pathlib import Path

from generate import (
    METHODS, REDIRECTS, SITE, TEST_ITEM, covers, handlers, inventory, module_files, page_aliases, player_guard,
    role_catalog, sources,
)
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
        # A test function outside a test module registers no route either.
        self.assertFalse([path for listener, _, path in routes if listener == "gateway" and path == "/"])
        self.assertIn(("public", "GET", "/en/account/privacy/export"), routes)
        # A nested constant path keeps the prefix of its nest call.
        self.assertIn(("internal", "POST", "/internal/v1/admin-control/delivery-dispositions"), routes)
        self.assertNotIn(("public", "POST", "/delivery-dispositions"), routes)

    def test_module_attributes_parse_in_linear_time(self):
        source = '#[a] #[cfg(test)]\n#[path = "b.rs"] mod a;\n\n#[cfg(feature = "x")]\npub(crate) mod c;\nmod d;\n'
        root = Path("/crate/src")
        self.assertEqual(list(module_files(root / "lib.rs", source)), [
            (root / "b.rs", True),
            (root / "c.rs", False), (root / "c/mod.rs", False),
            (root / "d.rs", False), (root / "d/mod.rs", False),
        ])
        # A pattern that can split this text in more than one way never finishes.
        run = "#[a]" * 1000
        self.assertEqual(list(module_files(root / "lib.rs", run)), [])
        self.assertIsNone(TEST_ITEM.search("#[cfg(test)]" + run))

    def test_site_fallback_answers_every_method_of_paths_without_a_route(self):
        files = dict(sources())
        _, permissions = role_catalog()
        methods, registrations = {}, {}
        for row in inventory(files, permissions):
            if row["listener"] == "public":
                methods.setdefault(row["path"], set()).add(row["method"])
                registrations[row["method"], row["path"]] = row["registrations"]
        line = next(number for number, text in enumerate(files[SITE].splitlines(), 1)
                    if ".fallback(redirects::redirect)" in text)
        fallback = {"source": f"{SITE}:{line}", "guard": {"kind": "anonymous"}}
        every = {method.upper() for method in METHODS}

        served = {path for (_, path), items in registrations.items() if fallback in items}
        aliases = set(page_aliases(files))
        for path in served:
            with self.subTest(path=path):
                self.assertEqual(methods[path], every)
        for path in served & aliases:
            for method in every:
                self.assertEqual(registrations[method, path], [fallback], path)
        self.assertLessEqual({"/servers", "/highscores", "/start", "/characters/{name}"}, served)

        # A matching route answers 405 for its other methods, so the fallback never runs.
        routed = aliases - served
        self.assertLessEqual({"/news", "/login", "/wiki/items", "/wiki/items/{slug}"}, routed)
        for path in routed:
            with self.subTest(path=path):
                self.assertLessEqual({"GET", "HEAD"}, methods[path])
                self.assertLessEqual(methods[path], {"GET", "HEAD", "POST"})

        # A pause unmounts the routes of these links and leaves them to the fallback.
        links = {f"{prefix}/email-change/{action}/{{token}}"
                 for prefix in ("", "/pl", "/en") for action in ("confirm", "revert")}
        self.assertEqual(served - aliases, links)
        for path in links:
            self.assertEqual(registrations["DELETE", path], [fallback])
            for method in ("GET", "HEAD", "POST"):
                guards = [item["guard"]["kind"] for item in registrations[method, path]]
                self.assertEqual(guards, ["signed-link", "anonymous"])

        for change, message in (
            ({SITE: files[SITE].replace(".fallback(redirects::redirect)", "")}, "does not mount the redirect fallback"),
            ({"crates/web/src/other.rs": "app.merge(redirects::router())"}, "mounted outside tests"),
        ):
            with self.assertRaisesRegex(ValueError, message):
                inventory({**files, **change}, permissions)
        self.assertNotIn(REDIRECTS, {item["source"].rsplit(":", 1)[0]
                                     for items in registrations.values() for item in items})

    def test_route_pattern_covers_only_paths_it_always_matches(self):
        self.assertTrue(covers("/wiki/{kind}/{key}", "/wiki/items/{slug}"))
        self.assertTrue(covers("/static/{*path}", "/static/css/{name}"))
        self.assertFalse(covers("/static/{*path}", "/static"))
        self.assertFalse(covers("/wiki/{slug}", "/wiki/items/{slug}"))
        # These two meet only when the slug is "events".
        self.assertFalse(covers("/{locale}/events", "/download/{slug}"))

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
        world = routes["POST", "/admin/world"]["actions"]
        self.assertEqual(world["publish"], permissions["ActivateGameCatalogSnapshots"])
        self.assertEqual(world["rollback"], permissions["ActivateGameCatalogSnapshots"])
        season_pass = routes["POST", "/{lang}/admin/pass/operator"]
        self.assertEqual(season_pass["all"], ["admin.access", "events.publish"])
        self.assertEqual(season_pass["actions"], {"publish-premium": permissions["ManagePremiumTime"]})
        self.assertNotIn("actions", routes["GET", "/{lang}/admin/pass/operator"])
        self.assertEqual(routes["POST", "/internal/v2/coins/intents"], {"kind": "mtls"})
        self.assertNotIn(("GET", "/internal/v2/coins/intents"), routes)

    def test_adm3_console_routes_declare_staff_grants_and_implicit_head(self):
        _, permissions = role_catalog()
        files = {
            path: contents for path, contents in sources()
            if path in {
                f"crates/admin/src/console/{name}.rs"
                for name in (
                    "alert_triage", "analytics_overview", "economy_query_charts", "event_instances", "log_search",
                    "node_telemetry", "world_daily",
                )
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
            ("/console/analytics/overview", ["game.analytics.read"]),
            ("/console/analytics/overview.css", ["game.analytics.read"]),
            ("/console/worlds/daily", ["game.world.read"]),
            ("/console/worlds/events", ["game.world.read"]),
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

    def test_player_commands_follow_the_permission_each_service_checks(self):
        files = dict(sources())
        _, permissions = role_catalog()
        module = "crates/admin/src/players"
        guards = {
            row["method"]: item["guard"] for row in inventory(files, permissions) for item in row["registrations"]
            if row["path"] == "/admin/players/{id}" and item["source"].startswith(f"{module}/http.rs")
        }
        self.assertEqual(guards["GET"]["any"], ["support.tickets.manage", "account.security.kick"])
        actions = guards["POST"]["actions"]
        self.assertEqual(actions["kick"], "account.security.kick")
        self.assertEqual(actions["note"], "support.tickets.manage")
        self.assertEqual(guards["POST"]["actionAll"]["edit-email"], ["support.tickets.manage"])
        # Every command that the page posts is in the inventory.
        posted = set()
        for file, source in files.items():
            if file.startswith(f"{module}/"):
                posted |= set(re.findall(r'form\.action == "([a-z-]+)"', source))
        self.assertLessEqual(posted, actions.keys())

        # The guard follows the code, also through a helper that does the check.
        body = files[f"{module}/mod.rs"]
        changed = body.replace("Permission::KickAccountSessions", "Permission::Access")
        self.assertTrue(changed != body)
        files[f"{module}/mod.rs"] = changed
        self.assertEqual(
            player_guard(files, f"{module}/http.rs", "post", permissions)["actions"]["kick"], "admin.access")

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
