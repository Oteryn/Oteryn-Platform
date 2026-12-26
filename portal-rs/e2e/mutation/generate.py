"""Regenerate the browser mutation inventory from Portal sources."""
import argparse
import json
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import staff_confirmation

if __package__:
    from .field_coverage import artifacts
else:
    from field_coverage import artifacts

PORTAL = Path(__file__).resolve().parents[2]
OUTPUT = Path(__file__).with_name("forms.json")
WRITE = re.compile(r"(?:(?<![\w:])|(?<=routing::))(post|put|patch|delete)\s*\(\s*([\w:]+|\|)")
ROUTE = re.compile(r"\.route\(\s*")
TOKEN = re.compile(r'"(?:\\.|[^"\\])*"|[(),]')
# A template token ends at its first closing delimiter. Each plain-text
# alternative excludes the opening characters handled by the other branches.
TEMPLATE = r"\{\{(?:[^}]|\}(?!\}))*\}\}|\{%(?:[^%]|%(?!\}))*%\}"
LONE_BRACE = r"\{(?![{%])"
DOUBLE_QUOTED = rf'(?:{TEMPLATE}|{LONE_BRACE}|[^"{{])*'
SINGLE_QUOTED = rf"(?:{TEMPLATE}|{LONE_BRACE}|[^'{{])*"
TAG = re.compile(
    rf"""<(form|input|button|select|option|textarea)\b((?:{TEMPLATE}|{LONE_BRACE}|"{DOUBLE_QUOTED}"|'{SINGLE_QUOTED}'|[^<>"'{{])*)>""",
    re.I,
)
ATTRIBUTE = re.compile(
    rf"""(?<![\w:-])([\w:-]+)\s*=\s*(?:"({DOUBLE_QUOTED})"|'({SINGLE_QUOTED})'|([^\s>"']+))""",
)
FORM_BOUNDARY = re.compile(r"(?P<open><form\b)|</form\s*>", re.I)
ACTION_FIELDS = {
    "accepted", "action", "allowed", "currency", "decision", "kind", "op",
    "operation", "participating", "profile", "publication_state", "severity", "status",
}
INLINE_METHOD = re.compile(r"MethodFilter::(POST|PUT|PATCH|DELETE)\b")
CONSTANT = re.compile(r'\bconst (\w+)\s*:\s*&str\s*=\s*"([^"]+)"')
STATEMENT_BODY = r"(?:(?!\{%|%\}).)*"
BRANCH_BODY = r"(?:(?!\{%).)*"
ACTION_CONDITIONAL = re.compile(rf"\{{% if ({STATEMENT_BODY}) %\}}({BRANCH_BODY})(?:\{{% else %\}}({BRANCH_BODY}))?\{{% endif %\}}")

# These are protocol receivers even when their paths look like regular HTTP routes.
NON_BROWSER = {
    "/oauth/token", "/__test/payments/webhook", "/api/v1/payments/provider-webhook",
    "/api/v1/native-account/coin-purchases/orders",
}
# These serve only as nested peer authentication probes.
PRIVATE_PROBES = {
    "crates/gameauth/src/runtime.rs", "crates/store/src/delivery_http.rs",
    "crates/store/src/purchase_http.rs", "crates/support/src/sanctions/enforcement.rs",
}
# These bindings resolve only on private Game and service ingress routers.
PRIVATE_BINDINGS = {
    ("crates/admin/src/analytics/mod.rs", "&path"),
    ("crates/characters/src/bootstrap/http.rs", "PATH"),
    ("crates/characters/src/lcfa/http.rs", "path"),
    ("crates/characters/src/restore/http.rs", "PATH"),
    ("crates/minigames/src/league/config.rs", "path"),
    ("crates/minigames/src/league/transport.rs", "path"),
    ("crates/playerdata/src/sessions.rs", "path"),
    ("crates/store/src/delivery_http.rs", "path"),
    ("crates/store/src/purchase_http.rs", "path"),
    ("crates/wallet/src/native_intent.rs", "path"),
}


def location(path, source, offset):
    return f"{path}:{source.count(chr(10), 0, offset) + 1}"


def attributes(tag):
    return {
        match[1].lower(): next(value for value in match.groups()[1:] if value is not None)
        for match in ATTRIBUTE.finditer(tag)
    }


def option_values(source, dynamic):
    for option in TAG.finditer(source):
        if option[1].lower() != "option":
            continue
        value = attributes(option[2]).get("value")
        if value is not None:
            yield from dynamic.get(value, [value])
            continue
        label = source[option.end():].split("</option", 1)[0].strip()
        variable = re.fullmatch(r"{{\s*(\w+)\s*}}", label)
        if variable:
            loop = re.search(r"{% for " + re.escape(variable[1]) + r" in (\[[^\]]+\]) %}", source)
            if loop:
                yield from json.loads(loop[1])
        elif label and "{" not in label and "<" not in label:
            yield label


DISCOVERY_STAFF = "crates/content/src/discovery/staff.rs"
COLLECTION_PVP = "templates/collection/pvp.html"
SUPPORT_PANEL = "crates/admin/src/support_web.rs"
CATALOG_PANEL = "crates/admin/src/commerce/panels/catalog.html"
PAYMENT_REVIEW = "crates/admin/src/commerce/panels/payments.html"
# The Rust support renderer replaced this detached template.
DETACHED_SUPPORT_TEMPLATE = "crates/admin/templates/support_record.html"
RUST_STRINGS = r'"[a-z_0-9]+"(?:\s*,\s*"[a-z_0-9]+")*\s*,?'
ACTION = rf'\(\s*"([a-z_]+)",\s*(&\[(?:{RUST_STRINGS})?\](?:\[\.\.\])?|[A-Z_]+)\s*\)'


def section(source, pattern):
    matches = re.findall(pattern, source, re.S)
    if len(matches) != 1:
        raise ValueError(f"expected one source binding for {pattern!r}, found {len(matches)}")
    return matches[0]


def support_bases(source):
    arms = section(source, r"fn base\(area: Area\) -> &'static str \{\s*match area \{(.*?)\}")
    constants = dict(CONSTANT.findall(source))
    bases = {
        area: target.strip('"') if target.startswith('"') else constants[target]
        for area, target in re.findall(r'Area::(\w+) => ("/[^"]+"|[A-Z_]+),', arms)
    }
    loops = re.findall(r'for area in \[([^\]]+)\]', source)
    if not loops or any(
        set(re.findall(r"Area::(\w+)", loop)) != bases.keys() for loop in loops
    ):
        raise ValueError("support area bases and router loops disagree")
    return bases


def support_forms(row, source, domain):
    bases = support_bases(source)
    arms, tail = section(
        source,
        r"let mut actions: Vec<\(&str, &\[&str\]\)> = match area \{(.*?)\n    \};(.*?)for \(action, fields\) in &actions",
    )
    replyable_tickets, tickets, reports, enforcement = section(
        arms,
        r"Area::Tickets\s+if matches!\(\s*record\.status\.as_str\(\),\s*"
        r'"[a-z_]+"(?:\s*\|\s*"[a-z_]+")*\s*\)\s*=>\s*\{\s*vec!\[(.*?)\]\s*\}\s*,?\s*'
        r"Area::Tickets => vec!\[(.*?)\],\s*"
        r"Area::Reports if report_status_choices\(&record.status\).is_empty\(\) => vec!\[\],\s*"
        r"Area::Reports => vec!\[(.*?)\],\s*Area::Enforcement => \{(.*)\}\s*$",
    )
    areas = [("Tickets", replyable_tickets), ("Tickets", tickets),
             ("Reports", reports), ("Enforcement", enforcement)]
    guarded = {}
    # One guard may offer several actions, so read each guarded block as a whole.
    for condition, pushes in re.findall(r"if (.*?)\{((?:\s*actions\.push\([^;]*\);)+)\s*}", tail, re.S):
        if condition.lstrip().startswith("area == Area::Tickets"):
            area = "Tickets"
        elif condition.strip() in {"can_verify", "can_link"}:
            section(source, r"let can_manage_report = area == Area::Reports(.*?);")
            section(source, rf"let {condition.strip()} = can_manage_report(.*?);")
            area = "Reports"
        else:
            raise ValueError(f"unresolved support action area: {condition}")
        guarded.setdefault(area, []).extend(re.findall(r"actions\.push\(" + ACTION + r"\);", pushes))
    if sum(map(len, guarded.values())) != tail.count("actions.push("):
        raise ValueError("unresolved guarded support action")

    choices = section(source, r"let choices: &\[&str\] = match \(\*field, area\) \{(.*?)\n            \};")
    report_choices = section(domain, r"fn report_status_choices\([^\n]+\{(.*?)\n\}")
    status_match = section(choices, r'\("status", Area::Enforcement\) => match record.status.as_str\(\) \{(.*?)\},')
    selections = {}
    for field, area, array in re.findall(
        rf'\("([a-z_]+)", (Area::\w+|_)[^)]*\)(?: if create)? => &\[({RUST_STRINGS})\]', choices, re.S
    ):
        selections.setdefault((field, area.removeprefix("Area::")), []).extend(json.loads("[" + array.rstrip().rstrip(",") + "]"))
    selections["status", "Reports"] = re.findall(r'"([a-z_]+)"', " ".join(re.findall(r"=> &(\[[^\]]*\])", report_choices)))
    selections["status", "Enforcement"].extend(
        re.findall(r'"([a-z_]+)"', " ".join(re.findall(r"=> &(\[[^\]]*\])", status_match)))
    )
    # Inventory fields are the union across the rendered states of each action.
    moderate_markup = [
        section(
            source,
            r'else if \*action == "moderate" && report_status_choices\(&record.status\) == \["closed"\]'
            r' \{(.*?)\n        \}',
        ),
        section(
            source,
            r'\n        if \*action == "moderate" && record\.messages\.iter\(\)\.any\(\|message\| message\.internal\)'
            r' \{(.*?)\n        \}',
        ),
    ]
    moderate_fields = list(dict.fromkeys(
        attributes(tag[2])["name"]
        for markup in moderate_markup
        for tag in TAG.finditer(markup) if tag[1] == "input"
    ))
    if moderate_fields != ["clear_moderator_notes"]:
        raise ValueError(f"unresolved report moderation fields: {moderate_fields}")
    actions_by_area = {}
    for area, actions in areas:
        entries = re.findall(ACTION, actions)
        if area == "Enforcement":
            resolved = len(entries) == actions.count("actions.push(")
        else:
            resolved = re.fullmatch(rf"{ACTION}(?:\s*,\s*{ACTION})*\s*,?", actions.strip())
        if not entries or not resolved:
            raise ValueError(f"unresolved support action list for {area}")
        actions_by_area.setdefault(area, []).extend(entries)

    for area, entries in actions_by_area.items():
        for action, fields in dict.fromkeys(entries + guarded.get(area, [])):
            if fields == "&[][..]":
                fields = ""
            elif fields.startswith("&["):
                fields = fields[2:-1]
            else:
                fields = section(source, rf"const {fields}: &\[&str\] = &\[(.*?)\];")
            inputs = re.findall(r'"([a-z_]+)"', fields)
            extra = {"sanction": ["create"], "character_sanction": ["create"], "reply": ["internal"]}
            submits = [{"name": "action", "value": action}]
            for field in inputs:
                for value in dict.fromkeys(selections.get((field, area), selections.get((field, "_"), []))):
                    submits.append({"name": field, "value": value})
            if area == "Reports" and action == "moderate":
                inputs.extend(moderate_fields)
            yield {**row, "actionVariants": [bases[area] + "/{id}"],
                   "fields": ["_csrf", "lock_version", "action", *extra.get(action, []), *inputs],
                   "submits": [*submits, {}]}


def bindings(path, source, all_sources):
    """Read the finite discriminants supplied to shared form templates."""
    if path == "crates/identity/src/recovery_key_http.rs":
        paths = [
            re.search(r'"\{prefix\}([^"]+)"', expression)[1]
            for _, expression, _ in registrations(source)
        ]
        form = next(tag for tag in TAG.finditer(source) if tag[1] == "form")
        target = attributes(form[2])["action"]
        account = re.search(r'{% if mode != "recover" %}.*?{% endif %}', target)[0]
        confirmation = re.search(r'{% if mode == "confirm" %}.*?{% endif %}', target)[0]
        variants = [
            target.replace(account, prefix).replace(confirmation, suffix)
            for prefix, suffix in [("account/", ""), ("", ""), ("account/", "/confirm")]
        ]
        expected = {"/" + variant.split("/", 2)[2] for variant in variants}
        if not expected <= set(paths):
            raise ValueError("recovery key form actions disagree with its router")
        return {target: variants}
    if path == "crates/bazaar/src/moderation_web.rs":
        paths = re.findall(r'\.route\(\s*"(/\{lang\}/account/bazaar/[^"]+)"', source)
        return {"": paths}
    if path == "templates/identity/email_change.html":
        owner = "crates/identity/src/email_change_http.rs"
        router = all_sources[owner]
        targets = [
            target
            for _, expression, handler in registrations(router)
            if any(verb == "post" and name in {"request", "recover", "confirm", "revert"}
                   for verb, name in WRITE.findall(handler))
            for target in route_paths(owner, expression, {}, router, all_sources)
        ]
        actions = re.findall(r'{% call manage_form\("([^"]+)"', source)
        return {"": targets, "{{ action }}": actions}
    if path == "templates/account/lifecycle.html":
        router = all_sources["crates/identity/src/account_lifecycle_http.rs"]
        targets = [
            json.loads(expression)
            for _, expression, handler in registrations(router)
            if any(verb == "post" and name in {"save", "delete", "cancel"} for verb, name in WRITE.findall(handler))
        ]
        if len(targets) != 3:
            raise ValueError("account lifecycle template expects preference, delete and cancel forms")
        return {"{{ action }}": targets}
    if path in {"templates/content/announcements.html", "templates/admin/events/form.html"}:
        owner = {
            "templates/content/announcements.html": "crates/content/src/announcements_staff.rs",
            "templates/admin/events/form.html": "crates/content/src/events/web.rs",
        }[path]
        renderer = all_sources[owner]
        targets = re.findall(r'\baction: (?:format!\()?"(/admin/[^"]+)"', renderer)
        if path == "templates/admin/events/form.html":
            action = renderer.split("action: id.map_or_else(", 1)[1].split("),\n", 2)[:2]
            targets = re.findall(r'"(/admin/[^"]+)"', "\n".join(action))
        result = {"{{ action }}": targets}
        if path == "templates/content/announcements.html":
            result["{{ severity }}"] = json.loads(section(source, r"\{% for severity in (\[[^\]]+\]) %\}"))
        return result
    if path == "templates/admin/wiki/action.html":
        edit = all_sources["templates/admin/wiki/edit.html"]
        return {"{{ action }}": re.findall(r'{% set action = "([^"]+)" %}', edit)}
    if path == "crates/admin/src/commerce/page.html":
        router = all_sources["crates/admin/src/commerce/http.rs"]
        commands = section(router, r"let commands: Vec<_> = \[(.*?)\n    \]")
        return {"{{action.key}}": re.findall(r'\(\s*"([^"]+)",\s*Command::', commands)}
    if path == "crates/admin/src/console/templates/page.html":
        console = all_sources["crates/admin/src/console/mod.rs"]
        operations = console.split("pub enum Operation {", 1)[1].split("}", 1)[0]
        return {
            "{{ path }}": re.findall(r'\.route\(\s*"(/console/[^"]+)"', console),
            "{{ section.operation }}": re.findall(r'#\[serde\(rename = "([^"]+)"\)\]', operations),
        }
    if path == "crates/admin/src/bazaar.rs":
        panel = section(source, r"let forms = vec!\[(.*?)\n    \];")
        route = section(source, r'\.route\("([^"]+)", get\(index::<A>\).post\(store::<A>\)\)')
        return {"": [route], "{{ form.action }}": re.findall(r'\bform\(\s*"([^"]+)"', panel)}
    if path == "crates/support/src/tickets/page.html":
        domain = all_sources["crates/support/src/tickets/mod.rs"]
        statuses = domain.split("pub const STATUSES:", 1)[1].split("];", 1)[0]
        router = all_sources["crates/support/src/tickets/web.rs"]
        base_pattern, staff = section(
            router, r'base: format!\(\s*"([^"]+)",\s*if staff \{ "([^"]+)" \} else \{ "" \}',
        )
        paths = [
            json.loads(expression) for _, expression, handler in registrations(router)
            if expression.startswith('"') and any(method == "post" for method, _ in WRITE.findall(handler))
        ]
        bindings = {"{{ option.value }}": re.findall(r'"([^"]+)"', statuses)}
        targets = {attributes(tag[2])["action"] for tag in TAG.finditer(source) if tag[1] == "form"}
        for target in sorted(targets):
            variants = [
                target.replace("{{ base }}", base_pattern.format(area, language="{lang}")).replace("{{ id }}", "{id}")
                for area in ("", staff)
            ]
            bindings[target] = [variant for variant in variants if variant in paths]
            if not bindings[target]:
                raise ValueError(f"support ticket form has no POST route: {target}")
        return bindings
    if path == "templates/content/discovery-editor.html":
        renderer = all_sources[DISCOVERY_STAFF]
        target = section(renderer, r'action: format!\("(\{\}\?lang=\{\})", self.kind.path\(self.id\), self.lang\)')
        return {"{{ action }}": [target.format(route, "{{ lang }}") for route in discovery_paths(renderer)]}
    if path == PAYMENT_REVIEW:
        router = all_sources[path.removesuffix(".html") + ".rs"]
        choices = section(router, r"fn review_path\(.*?\) -> &'static str \{(.*?)\n\}")
        legacy, panel = section(choices, r"if uri.0.path\(\) == (\w+) \{\s*\1\s*\} else \{\s*(\w+)\s*\}")
        constants = dict(CONSTANT.findall(router))
        return {"{{ path }}": [constants[name] for name in (legacy, panel)]}
    if path == COLLECTION_PVP:
        router = all_sources["crates/minigames/src/collection_pvp/http.rs"]
        route = section(router, r'\.route\(\s*"([^"]+)",\s*get\(page::<C, P>\).post\(action::<C, P>\),')
        return {"": [route]}
    if path == SUPPORT_PANEL:
        area = section(source, r"let form = GameSanctionForm \{\s*lang,\s*path: base\(Area::(\w+)\)")
        domain = all_sources["crates/admin/src/support.rs"]
        profiles = section(
            domain, r"impl GameSanctionProfile \{\s*pub const fn as_str\(self\) -> &'static str"
                    r" \{\s*match self \{(.*?)\}",
        )
        return {
            "{{ path }}/{{ request_key }}": [support_bases(source)[area] + "/{id}"],
            "{{ profile.as_str() }}": re.findall(r'Self::\w+ => "([^"]+)",', profiles),
        }
    if path == "crates/content/src/news.rs":
        action = source.split("let action = id.map_or_else(", 1)[1].split(");", 1)[0]
        create, edit = re.findall(r'"(/admin/news[^"]*)"', action)
        return {"{form_action}": [create, f"{create}?lang={{lang}}", f"{edit}?lang={{lang}}"]}
    if path == "crates/identity/src/consents_http.rs":
        consents = all_sources["crates/identity/src/consents.rs"]
        codes = consents.split("pub fn code(self)", 1)[1].split("}", 1)[0]
        return {"{{ item.kind }}": re.findall(r'Self::\w+ => "([^"]+)"', codes)}
    return {}


def form_blocks(source):
    start = None
    for boundary in FORM_BOUNDARY.finditer(source):
        if boundary.lastgroup == "open":
            if start is None:
                start = boundary.start()
        elif start is not None:
            yield start, source[start:boundary.end()]
            start = None


def conditional_targets(target):
    before, opening, condition = target.partition("{% if ")
    _, condition_end, branches = condition.partition(" %}")
    choices, closing, after = branches.partition("{% endif %}")
    if not (opening and condition_end and closing):
        return []
    positive, _, negative = choices.partition("{% else %}")
    return [before + branch + after for branch in (positive, negative)]


def collection_pvp_form(template, form):
    auth = section(template, r"\{% macro auth\(op\) %\}(.*?)\{% endmacro %\}")
    operation = section(form, r'\{% call auth\("([^"]+)"\) %\}\{% endcall %\}')
    form = form.replace(f'{{% call auth("{operation}") %}}{{% endcall %}}', auth.replace("{{ op }}", operation))
    deck = section(template, r"\{% macro deck_picker\(\) %\}(.*?)\{% endmacro %\}")
    form = form.replace("{% call deck_picker() %}{% endcall %}", deck)
    if "{% call " in form:
        raise ValueError("unresolved collection PvP form macro")
    return form


def forms(path, source, all_sources):
    if path == DETACHED_SUPPORT_TEMPLATE:
        if any(f'"{Path(path).name}"' in item for name, item in all_sources.items() if name != path):
            raise ValueError("the support record template is now used by a renderer")
        return
    # Normalize escaped HTML attribute delimiters in Rust string literals.
    source = source.replace(r'\"', '"')
    dynamic = bindings(path, source, all_sources)
    same_line = {}
    for start, form in form_blocks(source):
        if path == COLLECTION_PVP:
            form = collection_pvp_form(source, form)
        if path == "crates/content/src/news.rs":
            # The delete markup formats the helper after the closing form tag.
            end = start + len(form)
            if "reason_field(lang)" in (form + source[end:].split("\n", 1)[0]):
                form += section(source, r'fn reason_field\(lang: &str\) -> String \{.*?(<input[^>]+>)')
        tags = list(TAG.finditer(form))
        if not tags:
            continue
        attrs = attributes(tags[0][2])
        if attrs.get("method", "").lower() != "post":
            continue
        target = attrs.get("action", "")
        fields = []
        submits = []
        for tag in tags[1:]:
            field = attributes(tag[2])
            name = field.get("name")
            if tag[1].lower() == "select" and name == "{{ field.0 }}":
                condition = re.search(
                    r'{% (?:else )?if field\.0 == "(\w+)" %}\s*$', form[:tag.start()],
                )
                if condition:
                    name = condition[1]
            if name and path == COLLECTION_PVP and "{{ i }}" in name:
                first, end = section(form, r"\{% for i in (\d+)\.\.(\d+) %\}")
                fields.extend(name.replace("{{ i }}", str(i)) for i in range(int(first), int(end)))
            elif name:
                fields.extend(dynamic.get(name, [name]))
            if tag[1].lower() == "button" or field.get("type") in {"submit", "image"}:
                if field.get("type") in {"button", "reset"}:
                    continue
                submits.append({key: field[key] for key in ("name", "value", "formaction") if key in field})
            elif name in ACTION_FIELDS and field.get("type") in {"hidden", "radio"}:
                value = field.get("value", "")
                submits.extend({"name": name, "value": choice} for choice in dynamic.get(value, [value]))
            elif name in ACTION_FIELDS and tag[1].lower() == "select":
                options = form[tag.end():].split("</select", 1)[0]
                submits.extend({"name": name, "value": choice} for choice in option_values(options, dynamic))
        action_variants = conditional_targets(target)
        if "{{ action }}" in target:
            # Literal action loops in Askama templates emit one form per action.
            loop = re.search(r'{% for action in (\[[^\]]+\]) %}(?:(?!{% endfor %}).)*$', source[:start], re.S)
            if loop:
                action_variants = [target.replace("{{ action }}", action) for action in json.loads(loop[1])]
        if target in dynamic:
            action_variants = dynamic[target]
        else:
            for placeholder, choices in dynamic.items():
                if placeholder and placeholder in target:
                    action_variants = [target.replace(placeholder, choice) for choice in choices]
        if path == CATALOG_PANEL:
            router = all_sources[path.removesuffix(".html") + ".rs"]
            handler = "activate" if "revision" in fields else "stage" if "offer" in fields else None
            destination = section(router, rf'\.route\("([^"]+)", get\(\w+\).post\({handler}\)\)')
            action_variants = [destination + target]
        if path == SUPPORT_PANEL and target == "{}/{}/step-up":
            # Only an enforcement appeal acceptance renders the step-up form.
            action_variants = [support_bases(source)["Enforcement"] + "/{id}/step-up"]
        location_key = location(path, source, start)
        row = dict(source=location_key, action=target, actionVariants=action_variants,
                   fields=list(dict.fromkeys(fields)), submits=submits)
        rows = support_forms(row, source, all_sources["crates/admin/src/support.rs"]) \
            if path == SUPPORT_PANEL and target == "{}/{}" else [row]
        for result in rows:
            same_line[location_key] = same_line.get(location_key, 0) + 1
            yield {"source": location_key, "ordinal": same_line[location_key], **result}


def source_files():
    yield from sorted((PORTAL / "templates").rglob("*.html"))
    for root in ("crates", "bin"):
        for file in sorted((PORTAL / root).rglob("*")):
            if file.suffix == ".html":
                yield file
            if (file.suffix == ".rs" and "tests" not in file.parts
                    and not re.search(r"(?:^|_)tests?\.rs$|_test_db\.rs$", file.name)):
                yield file


def read_source(file):
    source = file.read_text()
    if file.suffix != ".rs":
        return source
    # The scanner reads rustfmt-formatted inline modules. Match the module's
    # closing brace at its opening indentation and preserve source line numbers.
    return re.sub(
        r"^([ \t]*)#\[cfg\(test\)\][ \t]*\n"
        r"(?:\1#\[[^\n]*\][ \t]*\n)*"
        r"\1(?:pub(?:\([^)\n]*\))? )?mod \w+ \{\n.*?^\1\}[ \t]*$",
        lambda match: "\n" * match[0].count("\n"),
        source,
        flags=re.M | re.S,
    )


def canonical(path):
    return re.sub(r"^/(?:pl|en|\{locale\})/", "/{lang}/", path)


def discovery_paths(source):
    arms = section(source, r"fn name\(self\) -> &'static str \{\s*match self \{(.*?)\}")
    names = dict(re.findall(r'Self::(\w+) => "([^"]+)",', arms))
    kinds = section(source, r"for kind in \[([^\]]*)\] \{")
    pattern = section(source, r'&format!\("([^"]+)", kind.name\(\)\)')
    return [pattern.format(names[kind]) for kind in re.findall(r"Kind::(\w+)", kinds)]


def route_paths(path, expression, constants, source, sources):
    if path == SUPPORT_PANEL and expression == '&format!("{}/{{id}}", base(area))':
        return [base + "/{id}" for base in support_bases(source).values()]
    if path == DISCOVERY_STAFF and expression == '&format!("/admin/discovery/{}/{{id}}", kind.name())':
        return discovery_paths(source)
    if path == "crates/admin/src/console/access.rs" and expression == "path":
        area = section(source, r'"(\w+)" => Router::new\(\)\s*\.route\(\s*path,\s*get\([^\n]+\.post\(')
        return [section(source, rf'\(\s*"([^"]+)",\s*Permission::\w+,\s*"{area}"\s*,?\s*\)')]
    if path == "crates/payments/src/coin_http.rs" and expression == "&path":
        checkout = sources["crates/payments/src/coin.rs"]
        pattern = section(source, r'let path = format!\("([^"]+)"\);')
        return [pattern.format(**dict(CONSTANT.findall(checkout)))]
    crate_constant = re.fullmatch(r"oteryn_(\w+)::(\w+)::([A-Z_]+)", expression)
    if crate_constant:
        crate, module, name = crate_constant.groups()
        directory = f"crates/{crate.replace('_', '-')}/src"
        for module_file in (f"{directory}/{module}.rs", f"{directory}/{module}/mod.rs"):
            value = dict(CONSTANT.findall(sources.get(module_file, ""))).get(name)
            if value is not None:
                return [value]
    qualified = re.fullmatch(r"(\w+)::([A-Z_]+)", expression)
    if qualified:
        module, name = qualified.groups()
        declaration = Path(path)
        pattern = rf'(?m)^\s*(?:#\[path = "([^"]+)"\]\s*)?(?:pub(?:\([^)]*\))? )?mod {module};'
        if not re.search(pattern, source):
            declaration = declaration.with_name("mod.rs")
            source = sources.get(declaration.as_posix(), "")
        filename = section(source, pattern)
        module_dir = declaration.parent if declaration.name == "mod.rs" else declaration.with_suffix("")
        module_file = declaration.parent / filename if filename else module_dir / f"{module}.rs"
        module_source = sources[module_file.as_posix()]
        return [dict(CONSTANT.findall(module_source))[name]]
    literal = re.fullmatch(r'"([^"]+)"', expression)
    formatted = re.fullmatch(r'&?format!\("([^"]+)"(?:,\s*[^)]+)?\)', expression)
    if literal:
        return [literal[1]]
    if formatted:
        value = formatted[1].replace("{{", "\x00").replace("}}", "\x01")
        value = re.sub(r"\{(\w+)\}", lambda m: constants.get(m[1], m[0]), value)
        value = value.replace("\x00", "{").replace("\x01", "}")
        if "{prefix}" in value:
            paths = [value.replace("{prefix}", "/{lang}")]
            if 'for prefix in ["",' in source:
                paths.append(value.replace("{prefix}", ""))
            return paths
        return [value]
    if expression in constants:
        return [constants[expression]]
    return []


def registrations(source):
    for route in ROUTE.finditer(source):
        depth = 0
        separator = None
        for token in TOKEN.finditer(source, route.end()):
            if token[0] == "(":
                depth += 1
            elif token[0] == ")" and depth:
                depth -= 1
            elif token[0] == ")":
                if separator is not None:
                    yield route.start(), source[route.end():separator].strip(), source[separator + 1:token.start()]
                break
            elif token[0] == "," and depth == 0 and separator is None:
                separator = token.start()


def inventory():
    sources = {file.relative_to(PORTAL).as_posix(): read_source(file) for file in source_files()}
    # Only a tree with the staff confirmation routes needs the RBAC catalog.
    permissions = (staff_confirmation.permission_catalog(sources[staff_confirmation.RBAC])
                   if staff_confirmation.CONFIRMATION in sources else None)
    routes = {}
    form_rows = []
    for path, source in sources.items():
        form_rows.extend(forms(path, source, sources))
        if not path.endswith(".rs"):
            continue
        if path.startswith(("crates/gateway/", "crates/internal-api/")):
            continue
        constants = dict(CONSTANT.findall(source))
        for offset, expression, tail in registrations(source):
            if path == "crates/web/src/lib.rs":
                match = re.match(r"(badge_routes|profile_routes)\b", tail.strip())
                if match:
                    tail = source.split(f"let {match[1]} = ", 1)[1].split("\n    );", 1)[0]
                    # profile_routes has a separate .on() after the initial get().
                    if match[1] == "profile_routes":
                        tail = source.split("let profile_routes = ", 1)[1].split("let badge_routes = ", 1)[0]
            methods = WRITE.findall(tail)
            methods.extend((method, "|") for method in INLINE_METHOD.findall(tail))
            if not methods:
                continue
            binding = expression.strip()
            endpoints = route_paths(path, binding, constants, source, sources)
            if not endpoints and (path, binding) not in PRIVATE_BINDINGS:
                site = location(path, source, offset)
                raise ValueError(f"{site} has an unresolved write-route binding: {binding}")
            for endpoint in endpoints:
                if (not endpoint.startswith("/") or endpoint.startswith("/internal/")
                        or endpoint in NON_BROWSER or endpoint.startswith("/api/v1/game-auth/")
                        or path == "crates/admin/src/control/http.rs"
                        or (endpoint == "/" and path in PRIVATE_PROBES)):
                    continue
                for method, handler in methods:
                    key = method.upper(), canonical(endpoint)
                    route_row = routes.setdefault(key, dict(method=key[0], route=key[1], sources=[]))
                    registration = dict(source=location(path, source, offset), handler=handler if handler != "|" else "inline closure")
                    if path == staff_confirmation.CONFIRMATION:
                        suffix = key[1].removeprefix("/{lang}")
                        registration["guard"] = staff_confirmation.guard(sources, suffix, permissions)
                    if registration not in route_row["sources"]:
                        route_row["sources"].append(registration)
    return dict(forms=form_rows, routes=[routes[key] for key in sorted(routes)])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail if any generated artifact is stale")
    args = parser.parse_args()
    generated = {OUTPUT: json.dumps(inventory(), indent=2, ensure_ascii=False) + "\n", **artifacts()}
    if args.check:
        stale = [path.name for path, expected in generated.items()
                 if not path.is_file() or path.read_text() != expected]
        if stale:
            parser.exit(1, f"{', '.join(stale)} is stale; rerun mutation/generate.py\n")
    else:
        for path, content in generated.items():
            path.write_text(content)


if __name__ == "__main__":
    main()
