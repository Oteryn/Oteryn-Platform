import unittest

from generate import handlers, inventory, role_catalog, sources


class AuthorizationInventory(unittest.TestCase):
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

    def test_staff_role_confirmation_inventory(self):
        self.assert_confirmation_routes("/admin/roles/confirm", ("GrantRoles",))

    def test_staff_enforcement_confirmation_inventory(self):
        self.assert_confirmation_routes(
            "/admin/moderation/enforcement/confirm",
            ("ManageSupportEnforcement", "GameSanctionRead", "GameSanctionEnforce"),
        )

    def assert_confirmation_routes(self, suffix, required):
        _, permissions = role_catalog()
        routes = {
            (row["listener"], row["method"], row["path"]): row["registrations"]
            for row in inventory(dict(sources()), permissions)
            if row["path"].endswith(suffix)
        }
        expected = {
            ("public", method, f"/{lang}{suffix}")
            for lang in ("pl", "en")
            for method in ("GET", "HEAD", "POST")
        }
        self.assertEqual(routes.keys(), expected)
        guard = {
            "kind": "staff",
            "all": [permissions[name] for name in ("Access", *required)],
        }
        for key, registrations in routes.items():
            with self.subTest(route=key):
                self.assertEqual(len(registrations), 1)
                registration = registrations[0]
                self.assertEqual(registration["guard"], guard)
                self.assertEqual(registration.get("implicitFrom"), "GET" if key[1] == "HEAD" else None)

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


if __name__ == "__main__":
    unittest.main()
