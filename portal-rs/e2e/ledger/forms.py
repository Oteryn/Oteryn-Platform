"""Inventory HTML forms in Askama templates using only the standard library."""

import argparse
import json
import re
from html.parser import HTMLParser
from pathlib import Path

LEDGER = Path(__file__).resolve().parent
PORTAL = LEDGER.parent.parent

FORUM_PUBLIC = "/{lang}/forum/actions/"
FORUM_STAFF = "/admin/forum/actions/"
EDITORIAL_HISTORY = (
    "/admin/announcements/{id}/revisions", "/admin/news/{id}/revisions",
    "/admin/pages/{slug}/{lang}/revisions",
)
BAZAAR_HISTORY = ("/{lang}/bazaar/history", "/{lang}/account/bazaar/history")
RUNTIME_ACTIONS = {
    "{{ self.journal_action() }}": "/{lang}/account/privacy/export?include_journal=true",
}

# Shared templates and implicit actions derive their destinations from Rust
# renderers. Keep the concrete alternatives for each form here.
ACTIONS = {
    "crates/payments/templates/account/statement.html": [("/{lang}/panel/payments/statement",)],
    "bin/oteryn-portal/templates/code_issuance.html": [
        ("/{lang}/admin/store/codes",),
    ],
    "crates/admin/src/commerce/panels/payments.html": [
        ("/admin/payment-review", "/admin/commerce/reconcile"), (), (),
        ("/admin/payment-review", "/admin/commerce/reconcile"),
    ],
    "crates/admin/src/console/templates/audit.html": [("/admin/console/audit",)],
    "crates/admin/src/console/templates/page.html": [
        ("/console/dashboard", "/console/worlds", "/console/nodes", "/console/database"),
    ] * 2,
    "crates/admin/src/console/templates/read.html": [
        ("/admin/console/players",), ("/admin/console/players",), ("/admin/console/audit",),
        ("/admin/console/players/retry",),
    ],
    "crates/admin/src/console/enforcement/templates/index.html": [
        ("/admin/console/enforcement",), ("/admin/console/enforcement/step-up",),
        ("/admin/console/enforcement",),
    ],
    "crates/admin/src/operations/page.html": [("/admin/operations/statistics",)],
    "crates/support/src/tickets/page.html": [
        ("/{lang}/support/tickets",),
        ("/{lang}/support/tickets/{id}/read",),
        ("/{lang}/support/tickets/{id}/attachments", "/{lang}/admin/support/tickets/{id}/attachments"),
        ("/{lang}/support/tickets/{id}/reply", "/{lang}/admin/support/tickets/{id}/reply"),
        ("/{lang}/support/tickets/{id}/status", "/{lang}/admin/support/tickets/{id}/status"),
    ],
    "templates/account/export.html": [("/{lang}/account/privacy/export",)],
    "templates/account/login/page.html": [("/{lang}/login",)],
    "templates/account/mfa/page.html": [("/{lang}/login",)] + [()] * 9,
    "templates/account/native_devices.html": [
        ("/{lang}/account/security/native-devices", "/account/security/native-devices"),
    ],
    "templates/admin/analytics.html": [
        tuple("/admin/analytics" + suffix for suffix in ("", "/activity", "/creatures", "/levels")),
    ],
    "templates/admin/analytics_economy.html": [("/admin/analytics/economy",)],
    "templates/admin/analytics_health.html": [("/admin/analytics/health",)],
    "templates/admin/analytics_overview.html": [("/console/analytics/overview",)] * 2,
    "templates/admin/commands.html": [("/console/commands", "/console/integrity/commands")],
    "templates/admin/data_browser/list.html": [("/admin/data/{table}",)],
    "templates/admin/data_browser/record.html": [
        ("/admin/data/{table}/row", "/admin/data/{table}/insert"), ("/admin/data/{table}/row",),
    ],
    "templates/admin/events/form.html": [("/admin/events", "/admin/events/{id}"), ()],
    "templates/admin/game-report.html": [("/console/reports/{report}",)] * 2,
    "templates/admin/integrity_case.html": [("/console/integrity/cases/{id}",)] * 3,
    "templates/admin/integrity_cases.html": [("/console/integrity",)] * 2,
    "templates/admin/integrity_watchlist.html": [("/console/integrity/watchlist",), (), ()],
    "templates/admin/live_worlds.html": [
        (), ("/{lang}/admin/console/worlds",), ("/{lang}/admin/console/worlds/drain",),
    ],
    "templates/admin/pages/edit.html": [("/admin/pages/{slug}/{lang}",)] * 2,
    "templates/admin/pages/index.html": [("/admin/pages",)],
    "templates/admin/wiki/action.html": [
        tuple("/admin/wiki/articles/{id}/" + action
              for action in ("submit-review", "return-draft", "publish", "unpublish", "archive")),
    ],
    "templates/admin/world_ops.html": [("/{lang}/admin/console/worlds/{id}/ops",)] * 2,
    "templates/badges/selection.html": [("/account/badges",)],
    "templates/bazaar/characters.html": [
        ("/{lang}/account/bazaar/sell",), ("/{lang}/bazaar/{listing}",), (),
    ],
    "templates/bazaar/discovery.html": [(), *[("/{lang}/bazaar/discovery",)] * 3],
    "templates/bazaar/history.html": [BAZAAR_HISTORY, (), BAZAAR_HISTORY, BAZAAR_HISTORY, (), (), ()],
    "templates/bazaar/item.html": [
        tuple("/{lang}/bazaar/items/{id}/" + action for action in ("accept", "reject")),
        tuple("/{lang}/bazaar/items/{id}/" + action for action in ("publish", "renew", "cancel")),
        (), (),
    ],
    "templates/bestiary/page.html": [("/{lang}/atlas/bestiary/{character}",)],
    "templates/community/referrals.html": [("/{lang}/account/referrals",)] * 4,
    "templates/community/world_uptime.html": [
        ("/admin/world-operations/{id}",), ("/admin/world-operations",),
    ],
    "templates/content/revisions.html": [
        EDITORIAL_HISTORY, tuple(route + "/{source}/restore" for route in EDITORIAL_HISTORY),
    ],
    "templates/content/announcements.html": [
        ("/admin/announcements", "/admin/announcements/{id}/edit"),
    ],
    "templates/deaths/index.html": [
        ("/deaths", "/{lang}/deaths", "/characters/{name}/deaths", "/{lang}/characters/{name}/deaths"),
    ],
    "templates/forum/board.html": [
        (FORUM_PUBLIC + "new-thread", FORUM_STAFF + "new-thread"), (FORUM_STAFF + "edit-board",),
    ],
    "templates/forum/index.html": [(FORUM_STAFF + "create-board",)],
    "templates/forum/moderate_post.html": [
        tuple(FORUM_STAFF + op for op in ("post-edit", "post-delete", "post-restore")),
    ],
    "templates/forum/moderate_thread.html": [
        tuple(FORUM_STAFF + op for op in ("lock", "pin", "move", "thread-edit", "thread-delete", "thread-restore")),
    ],
    "templates/forum/page.html": [("/{lang}/forum/search", "/admin/forum/search")],
    "templates/forum/post.html": [(FORUM_PUBLIC + "edit",), (FORUM_PUBLIC + "report",)],
    "templates/forum/preferences.html": [(FORUM_PUBLIC + op, FORUM_STAFF + op) for op in ("name", "email")],
    "templates/forum/thread.html": [
        (FORUM_PUBLIC + op, FORUM_STAFF + op) for op in ("subscribe", "read", "reply")
    ],
    "templates/guilds/page.html": [("/guilds", "/{lang}/guilds")],
    "templates/houses/page.html": [("/houses", "/{lang}/houses")],
    "templates/places/page.html": [("/{lang}/atlas/places",)],
    "templates/playerdata/items.html": [("/{lang}/panel/items/{world}/{character}",)],
    "templates/playerdata/journal.html": [
        ("/{lang}/account/journal",), ("/{lang}/account/journal/goals/{goal}",), ("/{lang}/account/journal",),
    ],
    "templates/playerdata/reports/email_settings.html": [("/{lang}/account/journal/reports/email",)],
    "templates/playerdata/reports/weekly-note.html": [("/{lang}/account/journal/reports/weekly-note",)],
    "templates/pages/online.html": [("/online", "/{lang}/online")],
    "templates/pages/rankings.html": [("/{lang}/rankings/{kind}",)],
    "templates/profile/settings.html": [("/account/characters/{name}/profile", "/{lang}/account/characters/{name}/profile")],
    "templates/search/index.html": [(), ("/search", "/{lang}/search")],
    "templates/stats/character/index.html": [("/{lang}/stats/characters/{id}/{tab}", "/{lang}/stats/compare")],
    "templates/stats/guilds/index.html": [("/stats/guilds", "/{lang}/stats/guilds")],
    "templates/stats/rankings/index.html": [("/{lang}/stats/rankings/{kind}",)],
    "templates/stats/world/index.html": [("/stats/world", "/{lang}/stats/world")],
    "templates/store/op_confirmation.html": [
        ("/{lang}/shop", "/{lang}/shop/transfer", "/{lang}/shop/authorize-auction/{listing}",
         "/{lang}/account/bazaar/{listing}/bids", "/{lang}/account/bazaar/{listing}/control"),
    ],
    "templates/support/sanctions.html": [("/{lang}/account/sanctions/{id}",)] * 2,
    "templates/wiki/calculators/page.html": [("/{lang}/wiki/calculators",)] * 4,
    "templates/wiki/entities_list.html": [("/wiki/{kind}", "/{lang}/wiki/{kind}")] * 2,
    "templates/wiki/index.html": [(), ("/wiki", "/{lang}/wiki", "/wiki/search", "/{lang}/wiki/search")],
}

CALCULATOR = "templates/wiki/calculators/page.html"

# These Rust renderers build forms at runtime. Their write registrations
# contribute route evidence, while the mutation inventory retains their markup.
ROUTE_ONLY_RENDERERS = {
    "crates/admin/src/bazaar.rs",
    "crates/admin/src/control/controls_http.rs",
    "crates/bazaar/src/game/runtime/browser.rs",
    "crates/bazaar/src/moderation_web.rs",
    "crates/characters/src/create_web/page.rs",
    "crates/community/src/party/party_view.rs",
    "crates/community/src/referrals/web.rs",
    "crates/content/src/news.rs",
    "crates/identity/src/consents_http.rs",
    "crates/identity/src/credentials_http.rs",
    "crates/identity/src/email_change_http.rs",
    "crates/identity/src/export_http.rs",
    "crates/identity/src/privacy_web.rs",
    "crates/identity/src/recovery_key_http.rs",
    "crates/identity/src/sessions_http.rs",
    "crates/minigames/src/puzzles/http.rs",
    "crates/playerdata/src/opt_out.rs",
    "crates/playerdata/src/places/http.rs",
    "crates/playerdata/src/reports/render.rs",
    "crates/store/src/web.rs",
    "crates/support/src/reports/web.rs",
    "crates/web/src/routes/verify.rs",
}

RUST_FORMS = {"crates/admin/src/support_web.rs", "crates/content/src/media.rs"}
DETACHED_SUPPORT_TEMPLATE = "crates/admin/templates/support_record.html"
ASKAMA = re.compile(r"{{(?:(?!{{|}}).)*}}|{%(?:(?!{%|%}).)*%}|{#(?:(?!{#|#}).)*#}", re.S)
PARAM = re.compile(r"{([^{}]+)}")


class Forms(HTMLParser):
    def __init__(self, source):
        super().__init__(convert_charrefs=True)
        self.forms = []
        self.current = None
        self.expressions = []

        # Protect quoted Rust expressions inside attributes while retaining line numbers.
        def mask(match):
            index = len(self.expressions)
            self.expressions.append(match[0])
            return f"__ASKAMA_{index}__" + "\n" * match[0].count("\n")

        self.feed(ASKAMA.sub(mask, source))
        self.close()

    def restore(self, value):
        return re.sub(r"__ASKAMA_(\d+)__", lambda m: self.expressions[int(m[1])], value)

    def handle_starttag(self, tag, attributes):
        attrs = {key: self.restore(value or "") for key, value in attributes}
        if tag == "form":
            self.current = dict(line=self.getpos()[0], action=attrs.get("action", ""),
                                method=attrs.get("method", "GET").upper(), fields=set(), buttons=[], hidden={})
            self.forms.append(self.current)
        elif self.current is not None:
            kind = attrs.get("type", "submit" if tag == "button" else "").lower()
            if tag in {"button", "input"} and kind in {"submit", "image"}:
                button = None
                if attrs.get("name"):
                    button = dict(name=attrs["name"], value=attrs.get("value", ""))
                self.current["buttons"].append((attrs.get("formaction"), attrs.get("formmethod"), button))
            elif tag in {"input", "select", "textarea"} and attrs.get("name"):
                self.current["fields"].add(attrs["name"])
                if tag == "input" and kind == "hidden":
                    self.current["hidden"][attrs["name"]] = attrs.get("value", "")

    def handle_endtag(self, tag):
        if tag == "form":
            self.current = None


def expand(action):
    opening = alternative = None
    for token in ASKAMA.finditer(action):
        if not token[0].startswith("{%"):
            continue
        directive = token[0][2:-2].strip()
        if opening is None:
            if re.match(r"if\b", directive):
                opening = token
        elif directive == "else" and alternative is None:
            alternative = token
        elif directive == "endif":
            positive = action[opening.end():alternative.start() if alternative else token.start()]
            negative = action[alternative.end():token.start()] if alternative else ""
            for branch in (positive, negative):
                yield from expand(action[:opening.start()] + branch + action[token.end():])
            return

    def parameter(token):
        if token[0].startswith("{{"):
            expression = token[0][2:-2].strip()
            parameter = "lang" if expression == "locale.0" else expression.rsplit(".", 1)[-1]
            return "{" + parameter + "}"
        return token[0]

    yield ASKAMA.sub(parameter, action)


def segments(pattern):
    return ["{}" if PARAM.fullmatch(part) and part != "{lang}" else part for part in pattern.split("/")]


def inventory_route(action, method, routes):
    candidates = []
    actual = segments(action)
    for route in routes:
        pattern = route["route"]
        expected = segments(pattern)
        if len(expected) != len(actual):
            continue
        if all(a == b or b == "{}" and a not in {"", "{lang}"} for a, b in zip(actual, expected)):
            candidates.append(route)
    return max(candidates, key=lambda row: (
        [part != "{}" for part in segments(row["route"])], method in row["methods"],
    ), default=None)


def generate():
    routes = json.loads((LEDGER.parent / "inventory.json").read_text())["routes"]
    mutations = json.loads((LEDGER.parent / "mutation" / "forms.json").read_text())
    registrations = {(row["route"].replace("{locale}", "{lang}"), method)
                     for row in routes for method in row["methods"]}
    for row in mutations["routes"]:
        if (row["route"].replace("{locale}", "{lang}"), row["method"]) not in registrations:
            crate = row["sources"][0]["source"].split("/")[1]
            routes.append(dict(route=row["route"], methods=[row["method"]], crate=crate))
    mutation_forms = {}
    for row in mutations["forms"]:
        mutation_forms.setdefault(row["source"], []).append(row)
    forms = []
    for template in sorted(p for root in ("templates", "crates", "bin") for p in (PORTAL / root).rglob("*.html")):
        filename = template.relative_to(PORTAL).as_posix()
        if filename == DETACHED_SUPPORT_TEMPLATE:
            continue
        parsed = Forms(template.read_text(encoding="utf-8")).forms
        overrides = ACTIONS.get(filename, [()] * len(parsed))
        if len(overrides) != len(parsed):
            raise ValueError(f"{filename} form mappings need updating")
        for form, actions in zip(parsed, overrides):
            rows = mutation_forms.get(f"{filename}:{form['line']}", [])
            if form["method"] == "POST" and len(rows) == 1:
                row = rows[0]
                if not actions:
                    actions = tuple(action for variant in row["actionVariants"] for action in expand(variant))
                form["fields"].update(row["fields"])
            destinations = {}
            for override, method, button in form["buttons"] or [(None, None, None)]:
                verb = (method or form["method"]).upper()
                override = RUNTIME_ACTIONS.get(override, override)
                for action in tuple(expand(override)) if override else actions or tuple(expand(form["action"])):
                    action = action.split("?", 1)[0].split("#", 1)[0]
                    if not action.startswith("/") or "{%" in action:
                        raise ValueError(f"{filename}:{form['line']} unresolved form action {action!r}")
                    buttons = destinations.setdefault((action, verb), [])
                    if button not in buttons:
                        buttons.append(button)
            for (action, method), buttons in sorted(destinations.items()):
                route = inventory_route(action, method, routes)
                if route and segments(route["route"]) == segments(action):
                    action = route["route"]
                # Inventory is provisional. Preserve forms on routes it omits.
                parts = template.relative_to(PORTAL).parts
                crate = route["crate"] if route else {
                    "templates/admin": "admin", "templates/content": "content",
                    "templates/profile": "characters",
                }.get("/".join(parts[:2]), parts[1] if parts[0] == "crates" else "web")
                entry = dict(template=filename, line=form["line"], action=action, method=method,
                             route_pattern=route["route"] if route else None, crate=crate,
                             fields=sorted(form["fields"]), buttons=buttons)
                if filename == CALCULATOR:
                    value = form["hidden"].get("calculator", "")
                    if not re.fullmatch(r"[a-z]+", value):
                        raise ValueError(f"{filename}:{form['line']} missing calculator operation")
                    entry["operation"] = dict(name="calculator", value=value)
                forms.append(entry)
    # The mutation generator resolves the runtime support and media forms.
    for row in mutations["forms"]:
        filename, line = row["source"].rsplit(":", 1)
        if filename not in RUST_FORMS:
            continue
        variants = row["actionVariants"] or list(expand(row["action"]))
        for action in variants:
            action = action.split("?", 1)[0].split("#", 1)[0]
            route = inventory_route(action, "POST", routes)
            if route is None or "POST" not in route["methods"]:
                raise ValueError(f"{row['source']} form has no POST route for {action}")
            entry = dict(template=filename, line=int(line), action=route["route"], method="POST",
                         route_pattern=route["route"], crate=route["crate"],
                         fields=sorted(row["fields"]), buttons=[None])
            operations = [submit for submit in row["submits"] if submit.get("name") == "action"]
            # The appeal step-up form verifies a code and carries no action.
            if filename == "crates/admin/src/support_web.rs" and not route["route"].endswith("/step-up"):
                [entry["operation"]] = operations
            forms.append(entry)
    locations = {(form["template"], form["line"]) for form in forms if form["method"] == "POST"}
    for row in mutations["forms"]:
        filename, line = row["source"].rsplit(":", 1)
        if (filename, int(line)) not in locations and filename not in ROUTE_ONLY_RENDERERS:
            raise ValueError(f"{row['source']} mutation form needs a ledger mapping or classification")
    return json.dumps(forms, indent=2, ensure_ascii=False) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    output = LEDGER / "forms.json"
    generated = generate()
    if args.check:
        if not output.is_file() or output.read_text(encoding="utf-8") != generated:
            parser.exit(1, "ledger/forms.json is stale; rerun ledger/forms.py\n")
    else:
        output.write_text(generated, encoding="utf-8")
