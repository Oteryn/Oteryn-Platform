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


if __name__ == "__main__":
    unittest.main()
