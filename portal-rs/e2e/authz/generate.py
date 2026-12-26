#!/usr/bin/env python3
"""Extract Axum route registrations and the built-in permission catalog."""
import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import staff_confirmation

from check_coverage import collect_coverage
from matrix_cases import OUTPUT as CASE_OUTPUT, existing_cells, generate_cases

PORTAL = Path(__file__).resolve().parents[2]
OUTPUT = Path(__file__).with_name("routes.json")
SITE = "crates/web/src/lib.rs"
REDIRECTS = "crates/web/src/redirects.rs"
METHODS = ("get", "head", "post", "put", "patch", "delete", "options", "trace", "connect")
STRING = r'"(?:[^"\\]|\\.)*"'
CHARACTER = r"'(?:[^'\\\n]|\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|[^\n]))'"
TOKEN_START = re.compile(CHARACTER + r'|r(?P<hashes>#{0,255})"|"|//|/\*|[()\[\]{},;]')
QUOTED_STRING = re.compile(STRING, re.S)
# Every attribute but the last ends its line, so attribute text has only one possible split.
ATTRIBUTES = r'(?:#\[[^\n]*\][ \t]*\n\s*)*(?:#\[[^\n]*\][ \t]*)?'
MODULE = re.compile(rf'(?m)^[ \t]*({ATTRIBUTES})(?:pub(?:\([^)]*\))?\s+)?mod (\w+)\s*;')
TEST_ITEM = re.compile(
    rf'#\[(?:cfg\(test\)|(?:tokio::)?test(?:\([^\n]*\))?)\]\s*{ATTRIBUTES}'
    r'(?:mod \w+\s*|(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn \w+[^;{]*?)\{'
)


def tokens(source, start=0):
    missing_end = set()
    while opening := TOKEN_START.search(source, start):
        first, end = opening.span()
        start = end
        text = opening[0]
        if text == '//':
            line_end = source.find('\n', end)
            end = len(source) if line_end == -1 else line_end
        elif text == '/*' or opening['hashes'] is not None:
            terminal = '*/' if text == '/*' else '"' + opening['hashes']
            closing = -1 if terminal in missing_end else source.find(terminal, end)
            if closing == -1:
                missing_end.add(terminal)
                if text != '/*':
                    start = end - 1
                continue
            end = closing + len(terminal)
        elif text == '"':
            if 'quoted string' in missing_end:
                continue
            quoted = QUOTED_STRING.match(source, first)
            if quoted is None:
                missing_end.add('quoted string')
                continue
            end = quoted.end()
        start = end
        yield source[first:end], first, end


def code_only(source):
    """Remove comments without shifting source locations."""
    parts = []
    start = 0
    for token, first, end in tokens(source):
        if token.startswith(("//", "/*")):
            parts.extend((source[start:first], re.sub(r'[^\n]', ' ', token)))
            start = end
    parts.append(source[start:])
    return ''.join(parts)


def arguments(source, opening):
    """Split a call's arguments at the top level of its delimiters."""
    stack = ["("]
    start = opening + 1
    for token, first, end in tokens(source, start):
        if token in ("(", "[", "{"):
            stack.append(token)
        elif token in (")", "]", "}"):
            stack.pop()
            if not stack:
                yield source[start:first].strip()
                return
        elif token == "," and len(stack) == 1:
            yield source[start:first].strip()
            start = end
    raise ValueError("unterminated Rust call")


def module_files(file, source):
    """Yield each declared module file and whether only tests compile that declaration."""
    children = file.parent if file.name in {"lib.rs", "main.rs", "mod.rs"} else file.with_suffix("")
    for match in MODULE.finditer(source):
        attributes, name = match.groups()
        alias = re.search(r'#\[path\s*=\s*"([^"]+)"\]', attributes)
        targets = [file.parent / alias[1]] if alias else [children / f"{name}.rs", children / name / "mod.rs"]
        for target in targets:
            yield target.resolve(), "#[cfg(test)]" in attributes


def sources():
    paths = sorted(path for root in ("crates", "bin")
                   for path in (PORTAL / root).glob("*/src/**/*.rs"))
    # The binary can mount a file that its own crate declares only for tests.
    declared = {test: set() for test in (True, False)}
    for path in paths:
        for module, test in module_files(path, path.read_text()):
            declared[test].add(module)
    test_only = declared[True] - declared[False]
    for file in paths:
        if ("tests" in file.parts or file.resolve() in test_only
                or re.search(r'(?:^|_)(?:test|tests|test_db)\.rs$', file.name)):
            continue
        source = code_only(file.read_text())
        for item in reversed(list(TEST_ITEM.finditer(source))):
            opening = item.end() - 1
            depth = 1
            for token, _, end in tokens(source, opening + 1):
                depth += (token == "{") - (token == "}")
                if depth == 0:
                    source = source[:item.start()] + re.sub(
                        r"[^\n]", " ", source[item.start():end]
                    ) + source[end:]
                    break
        yield str(file.relative_to(PORTAL)), source


def literal(expression):
    match = re.fullmatch(STRING, expression)
    return json.loads(match[0]) if match else None


def strings(expression):
    return [json.loads(match[0]) for match in re.finditer(STRING, expression)]


def role_catalog():
    source = (PORTAL / staff_confirmation.RBAC).read_text()
    permission_source, role_source = source.split("impl BuiltInRole {")
    permissions = staff_confirmation.permission_catalog(permission_source)
    roles = dict(re.findall(r'Self::(\w+)\s*=>\s*"([^"]+)"', role_source))
    defaults = {
        name: [permissions[p] for p in re.findall(r'Permission::(\w+)', body)]
        for name, body in re.findall(r'Self::(\w+)\s*=>\s*&\[(.*?)\]', role_source, re.S)
    }
    declared = re.findall(r'Self::(\w+)', role_source.split("];", 1)[0])
    if set(declared) != roles.keys() or roles.keys() != defaults.keys():
        raise ValueError("BuiltInRole::ALL, key and permissions disagree")
    return {roles[name]: defaults[name] for name in declared}, permissions


def route_calls(files):
    for file, source in files.items():
        quoted = [(first, end) for token, first, end in tokens(source)
                  if token.startswith(('"', 'r'))]
        for match in re.finditer(r'\.(route|nest_service)\s*\(', source):
            if any(start <= match.start() < end for start, end in quoted):
                continue
            path, handler, *_ = arguments(source, match.end() - 1)
            if match[1] == "nest_service":
                if not handler.startswith("ServeDir::new(") or literal(path) is None:
                    raise ValueError(f"{file}: unsupported nested service")
                path = json.dumps(literal(path).rstrip("/") + "/{*path}")
                handler = "get(static_file).head(static_file)"
            yield file, source, match.start(), path, handler


def section(source, pattern):
    matches = list(re.finditer(pattern, source, re.S))
    if len(matches) != 1:
        raise ValueError(f"expected exactly one match for {pattern!r}, got {len(matches)}")
    return matches[0][1]


def named_values(files, file, name):
    root, crate, *_ = file.split("/")
    simple = name.split("::")[-1]
    if "::" in name:
        module = name.split("::")[-2]
        candidates = [text for path, text in files.items()
                      if path.startswith(f"{root}/{crate}/")
                      and path.endswith((f"/{module}.rs", f"/{module}/mod.rs"))]
        aliases = re.findall(rf'#\[path\s*=\s*"([^"]+)"\]\s*mod {module}\s*;', files[file])
        candidates.extend(files[str(Path(file).parent / alias)] for alias in aliases)
    else:
        candidates = [files[file]]
    pattern = rf'\bconst {simple}\s*:\s*&str\s*=\s*({STRING})\s*;'
    values = {literal(m) for text in candidates for m in re.findall(pattern, text)}
    sibling = str(Path(file).with_name("mod.rs"))
    if not values and sibling in files:
        values = {literal(m) for m in re.findall(pattern, files[sibling])}
    if not values and "::" not in name:
        values = {literal(m) for path, text in files.items()
                  if path.startswith(f"{root}/{crate}/") for m in re.findall(pattern, text)}
    if len(values) != 1:
        raise ValueError(f"{file}: ambiguous constant {name}: {values}")
    return values.pop()


def handlers(expression):
    expression = expression.strip()
    methods = []
    if expression.startswith("("):
        methods.extend(handlers(next(arguments(expression, 0))).values())
    if expression.startswith("if "):
        depth = 0
        blocks = []
        for token, first, end in tokens(expression):
            if token == "{":
                if depth == 0:
                    start = first
                depth += 1
            elif token == "}":
                depth -= 1
                if depth == 0:
                    blocks.append((start, end))
        if len(blocks) != 2:
            raise ValueError(f"unresolved conditional method router {expression}")
        (first, middle), (alternate, end) = blocks
        if expression[middle:alternate].strip() != "else":
            raise ValueError(f"unresolved conditional method router {expression}")
        tail = expression[end:].strip()
        return handlers(expression[first + 1:middle - 1].strip() + tail) | handlers(
            expression[alternate + 1:end - 1].strip() + tail
        )
    pattern = re.compile(r'(?:^|\.)\s*(?:(?:axum::routing|oteryn_web::html|crate::html)::)?('
                         + "|".join((*METHODS, "any")) + r')(?:_service)?(?:\(|::)')
    openings = list(re.finditer(pattern, expression))
    depth = 0
    next_match = 0
    for token, first, end in tokens(expression):
        while next_match < len(openings) and openings[next_match].start() < end:
            match = openings[next_match]
            if depth == 0 and match.start() <= first:
                methods.append(match[1])
            next_match += 1
        if token in ("(", "[", "{"):
            if depth == 0 and token == "(" and expression[:first].rstrip().endswith(".merge"):
                merged = next(arguments(expression, first))
                methods.extend(handlers(merged).values())
            depth += 1
        elif token in (")", "]", "}"):
            depth -= 1
    if methods == ["any"]:
        return {method: method for method in METHODS}
    if not methods:
        raise ValueError(f"unresolved method router {expression}")
    result = {method: method for method in methods}
    if "get" in result and "head" not in result:
        result["head"] = "get"
    return result


def path_variants(files, file, source, position, path, handler):
    """Resolve the small set of Rust loops, matches and aliases that register routes."""
    before = source[:position]
    group = file.removeprefix("crates/")
    resolve = lambda name: named_values(files, file, name)
    name = handler.removesuffix(".clone()")
    if group == "web/src/routes/register.rs" and name == "signup":
        base = section(source, r"pub fn routes\(\).*?signup_routes\(([^\n]+)\)")
        extension = section(before, r"let signup = signup([^;]+);")
        handler = base + extension
    elif re.fullmatch(r"\w+", name):
        definitions = list(re.finditer(rf"\blet {name}\s*=\s*", before))
        if definitions:
            start = definitions[-1].end()
            depth = 0
            for token, first, _ in tokens(before, start):
                if token == ";" and depth == 0:
                    handler = before[start:first]
                    break
                depth += (token in ("(", "[", "{")) - (token in (")", "]", "}"))
    if handler == "loyalty_ranking::route(&state.db)":
        module = str(Path(file).with_name("loyalty_ranking.rs"))
        handler = section(files[module], r'pub\(super\) fn route\([^\n]*\{\s*(get\(\w+\))')
    direct = literal(path)
    if direct is not None:
        if group == "admin/src/control/http.rs" and not direct.startswith("/internal/"):
            direct = section(source, r'\.nest\(\s*"([^"]+)"') + direct
        permission = None
        if group == "admin/src/support_web.rs":
            permission = "@Enforcement"
        if group == "admin/src/console/access.rs":
            permission = section(source, r'\("' + re.escape(direct.rsplit("/", 1)[0])
                                 + r'",\s*Permission::(\w+),')
        return [(direct, handler, permission)]
    if re.fullmatch(r'(?:\w+::)*[A-Z][A-Z0-9_]*', path):
        url = resolve(path)
        if group == "admin/src/control/http.rs" and not url.startswith("/internal/"):
            url = section(source, r'\.nest\(\s*"([^"]+)"') + url
        return [(url, handler, "@Enforcement" if group == "admin/src/support_web.rs" else None)]
    if group == "web/src/entry_points.rs" and "{code}" in path:
        template = strings(path)[0]
        languages = re.findall(r'Language::(\w+)', section(before, r'for lang in \[([^\]]+)\]'))
        return [(template.replace("{code}", lang.lower()).replace("{{", "{").replace("}}", "}"),
                 handler, None) for lang in languages]
    if file == "bin/oteryn-portal/src/game_routes.rs":
        if path == "path" and handler.startswith("post_service(sessions"):
            session_file = "crates/playerdata/src/sessions.rs"
            values = section(files[session_file], r'const COMMANDS[^=]+=\s*&?\[(.*?)\];')
            names = [name.strip() for name in values.split(",") if name.strip()]
            return [(literal(name) or named_values(files, session_file, name), handler, None) for name in names]
        if "family.path()" in path:
            family = files["crates/community/src/families.rs"]
            values = section(family, r'pub fn path\(.*?match self \{(.*?)\}')
            prefix = strings(path)[0].split("{}")[0]
            return [(prefix + suffix, handler, None) for suffix in strings(values)]
    if group == "wiki/src/entities.rs" and path == '&format!("/wiki/{kind}")':
        # The loop mounts one exact path per entity kind, and {kind} stands for all of them.
        # Page aliases also name some of these paths, so list those separately.
        kinds = section(files["crates/wiki/src/domain.rs"], r'const ENTITY_KINDS[^=]+=\s*\[(.*?)\];')
        exact = {f"/wiki/{kind}" for kind in strings(kinds)}
        return [(url, handler, None) for url in
                ("/wiki/{kind}", *(alias for alias in page_aliases(files) if alias in exact))]
    if group == "admin/src/console/access.rs":
        branch = section(before, r'("(?:\w+)"|_)\s*=>\s*Router::new\(\)\s*$')
        rows = re.findall(r'\(\s*"(/[^"]+)",\s*((?:Permission::|super::\w+::)\w+),\s*"(\w+)"', before)
        explicit = set(re.findall(r'"(\w+)"\s*=> Router::new\(\)', source))
        areas = set(name for _, _, name in rows) - explicit if branch == "_" else {literal(branch)}
        if not areas:
            raise ValueError("console route has no areas")
        registrations = []
        for url, permission, name in rows:
            if name not in areas:
                continue
            prefix, variant = permission.rsplit("::", 1)
            if prefix.startswith("super::"):
                module = str(Path(file).with_name(prefix.split("::")[1] + ".rs"))
                variant = section(files[module], rf"const {variant}: Permission = Permission::(\w+)")
            registrations.append((url, handler, variant))
        return registrations
    if group == "admin/src/support_web.rs":
        if path == "base(area)":
            suffix = ""
            tickets = handler.startswith("get(ticket_queue")
        elif path == '&format!("{}/{{id}}", base(area))':
            suffix = "/{id}"
            tickets = None
        else:
            raise ValueError(f"unresolved support path {path}")
        bases = section(source, r'fn base\(area: Area\).*?match area \{([^}]+)\}')
        return [
            ((literal(url) or resolve(url)) + suffix, handler, "@" + variant)
            for variant, url in re.findall(r'Area::(\w+)\s*=>\s*(' + STRING + r'|[A-Z_]+)\s*,', bases)
            if tickets is None or tickets == (variant == "Tickets")
        ]
    if group == "content/src/discovery/staff.rs" and "kind.name()" in path:
        template = strings(path)[0].replace("{{id}}", "{id}")
        kinds = re.findall(r'Kind::(\w+)', section(before, r'for kind in \[([^\]]*)\]'))
        names = dict(re.findall(r'Self::(\w+) => "([^"]+)"',
                                section(source, r'fn name\(.*?match self \{([^}]+)\}')))
        requirements = dict(re.findall(r'Self::(\w+) => &\[([^\]]*)\]',
                                       section(source, r'fn permissions\(.*?match self \{([^}]+)\}')))
        index = int(section(source, r'kind\.permissions\(\)\[(\d+)\]'))
        return [
            (template.replace("{}", names[kind]), handler,
             re.findall(r'Permission::(\w+)', requirements[kind])[index])
            for kind in kinds
        ]
    if group == "forum/src/player.rs" and (path == "base" or "{base}" in path):
        template = "{base}" if path == "base" else strings(path)[0]
        staff = files["crates/forum/src/staff.rs"]
        permission = section(staff, r'configured_guard\(.*?Permission::(\w+)')
        return [
            (template.replace("{base}", literal(url)).replace("{{", "{").replace("}}", "}"),
             handler, guard)
            for code, guard in ((source, None), (staff, permission))
            for url in re.findall(r'\bread_routes\((' + STRING + r')\)', code)
        ]
    if group == "wallet/src/native_intent.rs" and path == "path":
        calls = ((file, r'unavailable_adapter\(issuer\(\s*(\w+),'),
                 ("crates/store/src/purchase_http.rs", r'native_intent::issuer\(\s*(\w+),'))
        return [(named_values(files, caller, section(files[caller], pattern)), handler, None)
                for caller, pattern in calls]
    if group == "internal-api/src/coins_v2.rs" and handler == "method":
        template = strings(path)[0]
        loop_rows = section(before, r'for route in \[([^\]]*)\]')
        suffixes = dict(re.findall(r'Self::(\w+) => "([^"]+)"',
                                   section(source, r'fn suffix\(.*?match self \{([^}]+)\}')))
        method_arms = section(before, r'let \(suffix, method\) = match route \{(.*?)\n        \};')
        write = section(method_arms, r'Route::Mutation\(mutation\) => \(mutation\.suffix\(\), (\w+\(handler\))\)')
        others = {variant: (literal(suffix), method) for variant, suffix, method in
                  re.findall(r'Route::(\w+) => \((' + STRING + r'), (\w+\(handler\))\)', method_arms)}
        routes = []
        for route in re.findall(r'Route::(\w+(?:\(Mutation::\w+\))?)', loop_rows):
            if mutation := re.fullmatch(r'Mutation\(Mutation::(\w+)\)', route):
                suffix, method = suffixes[mutation[1]], write
            else:
                suffix, method = others[route]
            routes.append((template.replace("{suffix}", suffix), method, None))
        return routes
    if group == "characters/src/lcfa/http.rs":
        return [(resolve(name), handler, None) for name in re.findall(r'mount\(([A-Z_]+),', source)]
    if group == "payments/src/coin_http.rs" and path == "&path":
        path = "&" + section(before, r'let path = (format!\([^;]+);')
    if group == "minigames/src/league/config.rs":
        names = section(source, r'const INGRESS_PATHS[^=]+=\s*\[(.*?)\];').split(",")
        return [(resolve(name.strip()), handler, None) for name in names if name.strip()]
    if group == "minigames/src/league/transport.rs" and path == "path":
        names = section(before, r'for path in \[([^\]]+)\]').split(",")
        return [(resolve(name.strip()), handler, None) for name in names if name.strip()]
    if group == "community/src/ingest.rs":
        values = re.findall(r'\bpath: "([^"]+)"', before)
        values += re.findall(r'let path = family.map_or\("([^"]+)"', before)
        return [(f"/internal/v1/game-public/{value}", handler, None) for value in values]
    if group == "community/src/families.rs":
        family = section(source, r'pub fn path\(.*?match self \{(.*?)\}')
        values = strings(family) + re.findall(r'let path = family.map_or\("([^"]+)"', before)
        return [(f"/internal/v2/game-public/{value}", handler, None) for value in values]
    if group == "community/src/today/http.rs" and "{path}" in path:
        values = strings(section(before, r'let path = if watermark (.*?);'))
        return [(f"/internal/v2/game-public/{value}", handler, None) for value in values]
    if group == "playerdata/src/sessions.rs":
        array = section(source, r'const COMMANDS[^=]+=\s*\[(.*?)\];')
        return [(url, handler, None) for url in [resolve("RECORDS"), *strings(array)]]

    format_match = re.match(r'&format!\(\s*(' + STRING + r')', path)
    template = literal(format_match[1]) if format_match else path.lstrip("&")
    if group == "admin/src/analytics/mod.rs":
        template = literal(section(before, r'let path = format!\((' + STRING + r')\)'))
    tuples = list(re.finditer(r'for (\([^)]*\)|\w+) in\s*\[(.*?)\]\s*\{', before, re.S))

    def loop(variable, first_only=False):
        for match in reversed(tuples):
            if re.search(rf'\b{variable}\b', match[1]):
                array = match[2]
                if first_only and match[1].startswith("("):
                    return re.findall(r'\(\s*(' + STRING + r'|[A-Z][A-Z_0-9]*)\s*,', array)
                if first_only:
                    values = [item.strip() for item in array.split(",") if item.strip()]
                    if all(literal(item) is not None or re.fullmatch(r"[A-Z][A-Z_0-9]*", item) for item in values):
                        return values
                return re.findall(STRING, array)
        raise ValueError(f"no source array for {variable}")

    if template == "path" or any("{" + v + "}" in template for v in ("path", "operation", "route")):
        if "{operation}" in template:
            variable = "operation"
        elif "{route}" in template:
            variable = "route"
        else:
            variable = "path"
        values = loop(variable, True)
        rows = []
        for value in values:
            url = literal(value) or resolve(value)
            expression = handler
            if handler in {"handler", "route"} or group == "wallet/src/wire.rs":
                array = next(m[2] for m in reversed(tuples) if re.search(rf'\b{variable}\b', m[1]))
                if group == "wallet/src/wire.rs":
                    method = re.search(re.escape(value) + r',\s*(true|false)', array)[1]
                    expression = "get(handle)" if method == "true" else "post(handle)"
                else:
                    expression = re.search(re.escape(value) + r',\s*(\w+\([^)]*\))', array)[1]
            adapted = url if template == "path" else template.replace("{" + variable + "}", url)
            rows.extend(expand_format(adapted, expression, loop, resolve, source, before))
        return rows
    if format_match:
        return expand_format(template, handler, loop, resolve, source, before)
    raise ValueError(f"unresolved path {path}")


def expand_format(template, handler, loop, resolve, source, before):
    variants = [template]
    for variable in re.findall(r'(?<!\{)\{(\w*)\}(?!\})', template):
        if not variable:
            segment = section(source, r'fn segment\(.*?match family \{(.*?)\}')
            families = re.findall(r'Family::(\w+)', section(before, r'for family in \[(.*?)\]'))
            values = re.findall(r'Family::(\w+) => "([^"]+)"', segment)
            values = [label for family, label in values if family in families]
        elif variable.isupper():
            values = [resolve(variable)]
        elif variable in {"prefix", "lang", "platform"}:
            # The houses loop adds an iterator modifier before its body.
            array = re.search(rf'for {variable} in \[([^\]]+)\]', before)
            values = strings(array[1]) if array else [literal(v) for v in loop(variable)]
        else:
            continue
        variants = [url.replace("{" + variable + "}", value) for url in variants for value in values]
    return [(url.replace("{{", "{").replace("}}", "}"), handler, None) for url in variants]


def panel_permissions(files, file, path, method):
    block = section(files[file], r'let panel_permissions:.*?= match .*? \{(.*?)\n    \};')
    patterns = list(re.finditer(
        r'\(([^\n]+?), ([^\n]+?)\)(?: if path\.starts_with\((' + STRING + r')\))?'
        r'\s*=>\s*(?:\{\s*)?&\[([^\]]*)\]', block
    ))
    if len(patterns) + 1 != block.count("=>"):
        raise ValueError("unresolved staff panel permission arm")
    for arm in patterns:
        paths, verbs, prefix, required = arm.groups()
        if verbs != "_" and method.upper() not in re.findall(r'Method::([A-Z]+)', verbs):
            continue
        if prefix:
            matches = path.startswith(literal(prefix))
        else:
            matches = any(path == (literal(value) or named_values(files, file, value))
                          for value in paths.split(" | "))
        if matches:
            return re.findall(r'Permission::(\w+)', required)
    return []


def function_body(source, name, parameters=""):
    """The body of the only function with this name whose parameters start like this."""
    found = list(re.finditer(rf'\bfn {name}\b(?:<[^(]*>)?\(\s*{parameters}', source))
    if len(found) != 1:
        raise ValueError(f"expected exactly one function {name}, got {len(found)}")
    opening = source.index("{", found[0].end())
    depth = 1
    for token, _, end in tokens(source, opening + 1):
        depth += (token == "{") - (token == "}")
        if depth == 0:
            return source[opening + 1:end - 1]
    raise ValueError(f"unterminated function {name}")


def checked_permission(source, name):
    """The first permission a service method checks, itself or in the helper it delegates to."""
    body = function_body(source, name, r"&self,\s*context: CheckContext\b")
    call = re.search(r'\bself\s*\.\s*(\w+)\(\s*context\s*,\s*(?:Permission::(\w+))?', body)
    if not call:
        raise ValueError(f"{name} checks no permission")
    return call[2] if call[1] == "check" else checked_permission(source, call[1])


def player_guard(files, file, method, permissions):
    """Resolve the read alternatives and the command permissions of a player's staff page."""
    module = str(Path(file).with_name("mod.rs"))
    players = files[module]
    if method == "get":
        return {"any": list(dict.fromkeys(
            permissions[checked_permission(players, handler)] for handler in ("account", "kick_view")))}
    change = function_body(files[file], "change")
    commands = section(change, r"match form\.action\.as_str\(\) \{(.*?)\n\s*_ =>")
    arms = re.split(r'"([a-z-]+)"\s*=>', commands)
    handlers = [(action, re.findall(r'\bs\s*\.\s*(\w+)\s*\(', arm)) for action, arm in zip(arms[1::2], arms[2::2])]
    handlers += [(action, [handler]) for action, handler in re.findall(
        r'if form\.action == "([a-z-]+)"[^{]*\{\s*match s\s*\.\s*(\w+)\(', change)]
    # A command run here names its own permission and the page permission it repeats.
    inline = re.findall(
        r'if form\.action == "([a-z-]+)" \{\s*let view_authority\b.*?permission: Permission::(\w+)'
        r'.*?view_authority\s*\.check\(db, context, Permission::(\w+)\)', change, re.S)
    if change.count("form.action ==") != len(handlers) - len(arms[1::2]) + len(inline):
        raise ValueError("unresolved player command comparison")
    actions = {}
    for action, called in handlers:
        if len(called) != 1:
            raise ValueError(f"unresolved player command {action}")
        actions[action] = permissions[checked_permission(players, called[0])]
    approval = section(players, r'pub async fn approve_reset\(.*?&self.auth,\s*context,\s*&\[(.*?)\]')
    action_all = {"approve-reset": [
        permissions[p] for p in re.findall(r"Permission::(\w+)", approval)
    ]}
    for action, granted, view in inline:
        actions[action] = permissions[granted]
        action_all[action] = [permissions[view]]

    # Two further command families name a field. Both also need the ticket permission.
    edits = files[str(Path(file).with_name("edits.rs"))]
    parsed = re.findall(r'"([a-z-]+)" => Some\(Self::(\w+)\)', function_body(edits, "parse"))
    required = dict(re.findall(r'Self::(\w+) => Permission::(\w+)', function_body(edits, "permission")))
    view = section(change[change.index("Field::parse("):], r'view_authority\s*\.check\(db, context, Permission::(\w+)\)')
    for action, field in parsed:
        granted = permissions[required[field]]
        if actions.setdefault(action, granted) != granted:
            raise ValueError(f"{action} has two permissions")
        action_all[action] = [permissions[view]]

    edit = files[str(Path(file).with_name("edit.rs"))]
    prefix = section(change, r'form\.action\.strip_prefix\("([^"]+)"\)')
    field_source = files["crates/identity/src/staff_account.rs"]
    keys = dict(re.findall(r'Self::(\w+) => "([^"]+)"', function_body(field_source, "key")))
    required = dict(re.findall(r'Field::(\w+) => Permission::(\w+)', function_body(edit, "permission")))
    if keys.keys() != required.keys():
        raise ValueError("player account fields and their permissions disagree")
    view = checked_permission(edit, "edit")
    for field, key in keys.items():
        actions[prefix + key] = permissions[required[field]]
        action_all[prefix + key] = [permissions[view]]
    return {"actions": actions, "actionAll": action_all}


def guard_for(files, file, url, method, permission, permissions):
    """Resolve listener credentials and explicit staff router boundaries."""
    group = file.removeprefix("crates/")
    public = ("public", {"kind": "anonymous"})
    if file == "bin/oteryn-portal/src/game_login.rs" and url == "/health":
        return "admission", public[1]
    if file == "bin/oteryn-portal/src/gateway.rs":
        return "gateway-release", public[1]
    if file == "bin/oteryn-portal/src/readiness.rs" and url != "/release/worker":
        return "admission", {"kind": "service-token"}
    if group == "web/src/observability.rs" and url == "/metrics":
        return "public", {"kind": "bearer"}
    if group == "gameauth/src/admission/http.rs":
        return ("admission", {"kind": "service-token"}) if url != "/health" else (
            "admission", {"kind": "anonymous"})
    if url.startswith("/internal/"):
        if group == "identity/src/termination/game_closure/http.rs":
            listener = "closure"
        elif group == "bazaar/src/game/runtime/transport.rs":
            listener = "bazaar"
        elif group == "minigames/src/league/transport.rs":
            listener = "league"
        else:
            listener = "internal"
        return listener, {"kind": "mtls"}
    if group == "gateway/src/lib.rs":
        return "gateway", {"kind": "client-credentials"} if url.startswith("/v1/") else public[1]
    if url == "/" and method == "post":
        return "embedded", {"kind": "mtls"}
    if group == "internal-api/src/bazaar.rs":
        return "internal", {"kind": "mtls"}
    if group in {"player-api/src/lib.rs", "player-api/src/account_feed.rs"}:
        return "public", {"kind": "bearer"}
    if group == "gameauth/src/devices_http.rs":
        return "native", {"kind": "anonymous" if "{*rest}" in url else "device-credentials"}
    if group in {"payments/src/provider_webhook.rs", "store/src/web_payments.rs"}:
        return "public", {"kind": "provider-signature"}

    path = re.sub(r'^/(?:pl|en|\{lang(?:uage)?\}|\{locale\})(?=/)', '', url)
    if group == "minigames/src/pass/operator.rs":
        grants = section(files[file], r"const ACCESS:.*?= \[([^\]]+)\]")
        guard = {"kind": "staff", "all": strings(grants)}
        if method == "post":
            # A season with Premium rewards needs one more permission.
            guard["actions"] = {
                "publish-premium": section(files[file], r'const PREMIUM: &str = "([^"]+)"'),
            }
        return "public", guard
    if (group == "content/src/news/discussion/web.rs" and method == "post" and "/admin/" not in path
            or group == "minigames/src/league/web.rs" and path.endswith("/prediction")):
        return "public", {"kind": "logged-in"}
    if file == "bin/oteryn-portal/src/code_routes.rs" and path == "/shop/codes/redeem":
        return "public", {"kind": "logged-in"}
    adm3_grants = {
        "/console/monitoring/nodes": ["GameNodeRead", "GameOpsRead"],
        "/console/monitoring/logs": ["GameOpsLogsRead"],
        "/console/monitoring/logs.js": ["GameOpsLogsRead"],
        "/console/monitoring/alerts": ["GameOpsRead"],
        "/console/monitoring/alerts/ack": ["GameOpsRead", "GameOpsWrite"],
        "/console/analytics/query-charts": ["GameAnalyticsRead"],
        "/console/analytics/overview": ["GameAnalyticsRead"],
        "/console/analytics/overview.css": ["GameAnalyticsRead"],
        "/console/worlds/daily": ["GameWorldRead"],
        "/console/worlds/events": ["GameWorldRead"],
    }
    if path in adm3_grants and group.startswith("admin/src/console/"):
        return "public", {
            "kind": "staff",
            "all": [permissions[grant] for grant in ["Access", *adm3_grants[path]]],
        }

    if path.startswith(("/admin", "/console/")) or path == "/console":
        if group == "admin/src/analytics/web.rs":
            # The economy read handler requires platform analytics after the shared guard.
            if path.startswith("/admin/analytics/economy"):
                return "public", {
                    "kind": "staff",
                    "all": [permissions["Access"], permissions["AdminAnalyticsView"]],
                }
            policy = section(files[file], r'async fn view_permission.*?\{(.*?)\n\}')
            platform, game = policy.split("else if", 1)
            return "public", {
                "kind": "staff",
                "all": [permissions["Access"]],
                "anyAll": [
                    [permissions[p] for p in re.findall(r'\.check\(context, Permission::(\w+)\)', branch)]
                    for branch in (platform, game)
                ],
            }
        else:
            alternatives = []
            if permission and permission.startswith("@"):
                area = permission[1:]
                support = files["crates/admin/src/support.rs"]
                choices = section(support, rf'Self::{area}\s*=>\s*&\[([^\]]*)\]')
                alternatives = re.findall(r'Permission::(\w+)', choices)
                permission = alternatives.pop() if len(alternatives) == 1 else "Access"
            if group == "admin/src/support_web.rs" and path.endswith("/enforcement/create"):
                permission = "ManageSupportEnforcement"
            if group == "admin/src/operations/mod.rs":
                code = files[file]
                routers = re.findall(r'let (\w+) = Router::new\(\)(.*?);', code, re.S)
                router = next(name for name, body in routers if json.dumps(path) in body)
                permission = section(code, rf'\(\s*{router},\s*Permission::(\w+)')
            if group.startswith("admin/src/commerce/panels/"):
                name = {
                    "/admin/payment-review": "payments::routes",
                    "/admin/store-catalog": "catalog::staging",
                    "/admin/store-activation": "catalog::activation",
                }[path]
                composition = files["crates/admin/src/commerce/panels/mod.rs"]
                permission = section(composition, rf'Permission::(\w+),\s*{name}\(')
            if group == "admin/src/commerce/http.rs" and path == "/admin/commerce/reconcile":
                permission = "ReconcilePayments"
            if file == staff_confirmation.CONFIRMATION:
                return "public", staff_confirmation.guard(files, path, permissions)
            if group == "forum/src/staff.rs":
                permission = section(files[file], r'configured_guard\(.*?Permission::(\w+)')
            if not permission:
                boundary = []
                pending_guard = False
                for token in re.finditer(
                    r'\b(?:configured_guard(?:_from)?|guarded)\(|Permission::(\w+)', files[file],
                ):
                    if token[1] is None:
                        pending_guard = True
                    elif pending_guard:
                        boundary.append(token[1])
                        pending_guard = False
                if len(set(boundary)) == 1:
                    permission = boundary[0]
            web_panel = "crates/admin/src/web.rs"
            if group in {
                "admin/src/web.rs", "admin/src/charts/mod.rs", "admin/src/system/mod.rs",
                "admin/src/character_cases/web.rs", "admin/src/world_operations/http.rs",
                "admin/src/operational_mail/http.rs",
            }:
                required = ["Access", *panel_permissions(files, web_panel, path, method)]
            else:
                required = list(dict.fromkeys(["Access", permission])) if permission else []
            if group == "admin/src/character_cases/web.rs" and path.endswith("/review"):
                required.append(section(files["crates/admin/src/character_cases.rs"],
                                        r'const REVIEW: Permission = Permission::(\w+)'))
            if group == "admin/src/operational_mail/http.rs":
                if method == "get":
                    policy = section(files[file], r'async fn visible<.*?Ok\((.*?)\)\n\}')
                    alternatives = re.findall(r'Permission::(\w+)', policy)
                else:
                    handler = "compose" if path == "/admin/operational-mail" else "decide"
                    required.append(section(files[file], rf'async fn {handler}<.*?charge\(.*?Permission::(\w+)'))
            if group == "admin/src/console/sanctions.rs":
                policy = section(files[file], r'async fn authorize\(.*?for permission in \[([^\]]*)\]')
                required = re.findall(r'Permission::(\w+)', policy)
                if method == "post":
                    write = section(files[file], r'Self::Mute \| Self::Jail => Permission::(\w+)')
                    ban = section(files["crates/admin/src/rbac/catalog.rs"],
                                  r'StaffOperation::Ban \| StaffOperation::Unban => \{\s*Self::(\w+)')
                    alternatives = [write, ban]
            if group == "admin/src/console/enforcement/mod.rs":
                policy = section(files[file], r'&\[(\s*Permission::Access,\s*Permission::GameSanctionRead,[^\]]*)\]')
                required = ["Access", "GameSanctionRead"] if method == "get" else re.findall(
                    r'Permission::(\w+)', policy
                )
            if group in ("admin/src/console/ip_bans.rs", "admin/src/console/name_locks.rs") and method == "post":
                required.append(section(files[file], r'async fn may_change.*?Permission::(\w+)'))
            if group == "community/src/worlds/uptime.rs":
                required = ["Access", section(files[file], r'const NOTICE_PERMISSION: Permission = Permission::(\w+)')]
            if group == "content/src/news/discussion/web.rs":
                news = files["crates/content/src/news.rs"]
                required = ["Access", section(news, r'configured_guard_from\(\s*admin_router_at\(.*?Permission::(\w+)')]
            if group == "playerdata/src/hunts_web.rs":
                assembly = files["bin/oteryn-portal/src/main.rs"]
                required = ["Access", section(assembly, r'hunts::web::status_router\(\),.*?Permission::(\w+)')]
                required = list(dict.fromkeys(required))
            if group == "web/src/lib.rs" and path == "/admin/character-services":
                service = files["crates/characters/src/services/operator.rs"]
                keys = section(service, r'rp\.permission IN \((.*?)\)')
                return "public", {"kind": "staff", "all": re.findall(r"'([^']+)'", keys)}
        if not required:
            return "public", {"kind": "unresolved"}
        result = {"kind": "staff", "all": [permissions[p] for p in required]}
        if alternatives:
            result["any"] = [permissions[p] for p in alternatives]
        if group == "admin/src/commerce/http.rs" and path != "/admin/commerce/reconcile":
            policy = section(files[file], r"async fn authorize_panel.*?for permission in \[(.*?)\]")
            result["any"] = [permissions[p] for p in re.findall(r"Permission::(\w+)", policy)]
            if method == "post":
                commands = files["crates/admin/src/commerce/mod.rs"]
                clauses = section(commands, r'pub fn permission\(&self\).*?match self \{(.*?)\n        \}')
                arms = re.findall(
                    r'([^=]+?)=>\s*(?:rbac::Permission::(\w+)\s*,|\{\s*rbac::Permission::(\w+)\s*\})',
                    clauses
                )
                if len(arms) != clauses.count("=>"):
                    raise ValueError("unresolved commerce command permission arm")
                command_permissions = {
                    variant: permissions[direct or block]
                    for matches, direct, block in arms
                    for variant in re.findall(r"Self::(\w+)", matches)
                }
                form_arms = section(files[file], r'let command = match \(action.as_str\(\).*?\{(.*?)\n        _ =>')
                actions = re.findall(
                    r'\("([^"]+)",[^\n]+\)\s*=>\s*(?:\{\s*)?Command::(\w+)', form_arms
                )
                if len(actions) != form_arms.count("=>"):
                    raise ValueError("unresolved commerce form action")
                result["actions"] = {action: command_permissions[variant] for action, variant in actions}
        if group == "admin/src/console/access.rs" and method == "get":
            area = path.rsplit("/", 1)[1]
            if area in ("access", "audit", "players"):
                handler = files[f"crates/admin/src/console/{area}.rs"]
                if area == "access":
                    expression = section(handler, r"pub\(crate\) async fn page<(.*?)let lang =")
                elif area == "audit":
                    expression = section(handler, r"pub\(crate\) async fn page(.*?)if !platform && !game")
                else:
                    expression = section(handler, r"let can_search = (.*?)let lang =")
                result["any"] = re.findall(r'\.check\(actor, "([^"]+)"\)', expression)
        if group == "admin/src/console/access.rs" and path.endswith("/players") and method == "post":
            handler = files["crates/admin/src/console/players.rs"]
            result["all"].append(section(handler, r'async fn search.*?\.check\(actor, "([^"]+)"\)'))
        if group == "wiki/src/web.rs":
            repo = files["crates/wiki/src/repository.rs"]
            article = "/admin/wiki/articles"
            editor_paths = {
                article + "/create", article + "/{id}", article + "/{id}/edit",
                article + "/{id}/preview/{locale}", article + "/{id}/revisions",
            }
            manage = section(repo, r'pub async fn create\(.*?\.authorize\(context, Permission::(\w+)')
            publish = section(repo, r'pub async fn restore\(.*?\.authorize\(context, Permission::(\w+)')
            if path in editor_paths or (path == article and method == "post"):
                result["all"].append(permissions[manage])
            if path == article + "/{id}/revisions/{source}/restore":
                result["all"].append(permissions[publish])
            if path == article + "/{id}/{action}":
                transition = section(repo, r'pub async fn transition(.*?)let mut tx')
                choices = re.findall(r'Permission::(\w+)', transition)
                result["actions"] = {
                    "publisher": permissions[choices[0]], "editor": permissions[choices[1]],
                }
        if group == "content/src/events/web.rs" and path == "/admin/events/{id}/status":
            repository = files["crates/content/src/events/repository.rs"]
            transition = section(repository, r"pub async fn transition.*?&\[(.*?)\]")
            result["all"] = list(dict.fromkeys([
                *result["all"], *(permissions[p] for p in re.findall(r"Permission::(\w+)", transition)),
            ]))
        if group == "admin/src/players/http.rs" and path == "/admin/players":
            required = section(files[file], r'async fn search.*?s.check\(context, Permission::(\w+)')
            result["all"].append(permissions[required])
        if group == "admin/src/players/http.rs" and path == "/admin/players/{id}":
            result.update(player_guard(files, file, method, permissions))
        if group == "world/src/admin.rs":
            required = section(files[file], r'if let Err\(status\) = authorize\(&s, context, Permission::(\w+)')
            result["all"].append(permissions[required])
            if method == "post":
                actions = section(files[file], r'let permission = match form.action.as_str\(\) \{(.*?)_ =>')
                arms = re.findall(r'((?:"[^"]+"\s*\|\s*)*"[^"]+")\s*=>\s*Permission::(\w+)', actions)
                if len(arms) != actions.count("=>"):
                    raise ValueError("unresolved world action permission arm")
                result["actions"] = {
                    action: permissions[name]
                    for alternatives, name in arms for action in re.findall(r'"([^"]+)"', alternatives)
                }
        if group == "admin/src/console/mod.rs" and path != "/console":
            feature = path.rsplit("/", 1)[1]
            pages = section(files[file], r"fn page\(self\).*?match self \{([^}]+)\}")
            operation = section(pages, rf'Self::(\w+)(?: \| Self::\w+)* => "{feature}",')
            expression = section(files[file], rf'Self::{operation}(?: \| Self::\w+)* => ([^,]+\.as_str\(\)|\w+::PERMISSION),')
            if expression.endswith("::PERMISSION"):
                module = str(Path(file).with_name(expression.split("::")[0] + ".rs"))
                expression = section(files[module], r'const PERMISSION: &str = ([^;]+);')
            permission = literal(expression)
            if permission is None:
                if expression == "crate::audit::BINDING_ALARM_PERMISSION.as_str()":
                    expression = section(files["crates/admin/src/audit.rs"],
                        r'const BINDING_ALARM_PERMISSION: .*?=\s*([^;]+);')
                permission = permissions[re.search(r"Permission::(\w+)", expression)[1]]
            result["all"].append(permission)
        return "public", result

    if method == "get" and group == "identity/src/passkeys_http.rs" and not path.endswith("/manage"):
        return public
    if group == "stats/src/watch/http.rs":
        return "public", {"kind": "bearer"}
    if group == "atlas/src/bestiary/web.rs":
        return "public", {"kind": "logged-in"}
    if group == "bazaar/src/game/runtime/browser.rs" and path == "/bazaar/items/new":
        return "public", {"kind": "logged-in"}
    if group == "playerdata/src/hunts_web.rs" and path.endswith("/share"):
        return public
    if group == "store/src/web.rs" and path == "/shop" and method == "post":
        # The configured browser shop keeps purchases off until it has owner authority.
        return public
    if path.startswith(("/account/", "/panel/", "/support/tickets", "/support/reports", "/support/appeals",
                        "/password/change", "/atlas/private-markers", "/atlas/map-reports",
                        "/atlas/places", "/puzzles", "/collection", "/pass", "/shop",
                        "/api/v1/stats/watches")) or path == "/account":
        if "/passkeys/authenticate/" in path:
            return public
        return "public", {"kind": "logged-in"}
    if path in ("/mfa", "/mfa/enroll", "/mfa/confirm", "/mfa/devices", "/mfa/manage",
                "/mfa/native-devices", "/mfa/replace/confirm", "/logout"):
        return "public", {"kind": "logged-in"}
    if group == "forum/src/player.rs" and path in ("/forum/preferences", "/forum/actions/{action}"):
        return "public", {"kind": "logged-in"}
    if path.startswith("/party") and method != "get":
        return "public", {"kind": "logged-in"}
    if group == "payments/src/coin_http.rs":
        if path.startswith("/api/"):
            return "public", {"kind": "bearer"}
        return "public", {"kind": "anonymous" if method not in ("get", "post") else "logged-in"}
    if group == "gameauth/src/oauth/oauth_http.rs":
        return "public", {"kind": "oauth-grant" if path == "/oauth/token" else "logged-in"}
    if (group == "identity/src/email_change_http.rs" and path.startswith("/email-change/")
            or group == "identity/src/account_lifecycle_http.rs" and path in ("/unsubscribe", "/unsubscribe/confirm")
            or path in ("/staff-invite", "/staff-invitation")
            or group == "web/src/routes/verify.rs" and path == "/verify-email"):
        return "public", {"kind": "signed-link"}
    return public


def refusal_for(files, listener, file, url):
    """Protocol refusals that have exact outcomes independently of browser RBAC."""
    if listener == "gateway" and url.startswith("/v1/"):
        source = "crates/gateway/src/wire.rs" if url.endswith("/login") else file
        marker = "if !visible(&r.game_login_ticket" if url.endswith("/login") else "if !s.protocol3 {"
        lines = files[source]
        if source == file:
            start = lines.index("async fn recovery_front")
        else:
            start = 0
        position = lines.index(marker, start)
        return dict(status=400, source=f"{source}:{lines.count(chr(10), 0, position) + 1}")
    if listener == "internal":
        tls = (PORTAL / "bin/oteryn-portal/src/internal_tls.rs").read_text()
        marker = ".with_client_cert_verifier(verifier)"
        refusal = dict(tlsAlert="certificate_required",
                       source=f"bin/oteryn-portal/src/internal_tls.rs:{tls[:tls.index(marker)].count(chr(10)) + 1}")
        if url in ("/internal/v1/game-auth/native-scope-assignments",
                   "/internal/v1/game-auth/native-scope-revocations"):
            peer_source = "crates/gameauth/src/scopes.rs"
            source = files[peer_source]
            marker = "return guard::failure(StatusCode::UNAUTHORIZED)"
            line = source.count(chr(10), 0, source.index(marker)) + 1
            refusal["wrongIdentity"] = dict(status=401, source=f"{peer_source}:{line}")
        return refusal
    if listener == "admission" and file == "crates/gameauth/src/admission/http.rs" and url != "/health":
        marker = "if !tokens.authenticates(headers)"
        status = 401
    elif url == "/__test/payments/webhook":
        marker = "let Some(signature) = signature else"
        status = 400
    elif url == "/api/v1/payments/provider-webhook":
        marker = "Delivery::Unauthenticated => StatusCode::UNAUTHORIZED"
        status = 401
    elif file == "crates/atlas/src/bestiary/web.rs":
        marker = "return StatusCode::UNAUTHORIZED.into_response()"
        status = 401
    else:
        return None
    source = files[file]
    position = source.index(marker)
    return dict(status=status, source=f"{file}:{source.count(chr(10), 0, position) + 1}")


def page_aliases(files):
    return strings(section(files[REDIRECTS], r'const MAPPINGS[^=]+=\s*&\[(.*?)\];'))[::2]


def covers(pattern, path):
    """Whether one route pattern matches every path that another one describes."""
    parts, segments = pattern.split("/"), path.split("/")
    if parts[-1].startswith("{*"):
        parts.pop()
        if len(segments) <= len(parts):
            return False
        segments = segments[:len(parts)]
    return len(parts) == len(segments) and all(
        part == segment or part.startswith("{") for part, segment in zip(parts, segments))


def add_site_fallback(files, rows):
    """Add the page aliases and mail links that the site fallback serves.

    Axum calls the fallback, whatever the method, for a path that no route matches. When a
    route does match, it answers its other methods with 405 and the fallback adds nothing.
    An alias with a route of its own keeps only that route here, also when a setting can
    unmount it (/login and /forgot-password).
    """
    if any("redirects::router" in source for source in files.values()):
        raise ValueError("the redirect test router is mounted outside tests")
    fallback = files[SITE].find(".fallback(redirects::redirect)")
    if fallback < 0:
        raise ValueError(f"{SITE} does not mount the redirect fallback")
    item = {"source": f"{SITE}:{files[SITE].count(chr(10), 0, fallback) + 1}", "guard": {"kind": "anonymous"}}

    def add(url, method, registrations):
        rows.setdefault(("public", url, method), {
            "listener": "public", "path": url, "method": method.upper(), "registrations": []
        })["registrations"].extend(registrations)

    mounted = {url for listener, url, _ in rows if listener == "public"}
    for alias in page_aliases(files):
        if alias in mounted:
            continue
        patterns = [url for url in mounted if covers(url, alias)]
        if len(patterns) > 1:
            raise ValueError(f"{alias}: more than one route matches: {sorted(patterns)}")
        for method in METHODS:
            if not patterns:
                add(alias, method, [item])
            elif row := rows.get(("public", patterns[0], method)):
                add(alias, method, row["registrations"])

    # Their module mounts these links only while email changes are available. The fallback
    # exists to answer them during a pause, so list it after the concrete registration.
    redirect = section(files[REDIRECTS], r'pub async fn redirect\((.*?)EMAIL_CHANGE_LINKS')
    links = section(files[REDIRECTS], r'const EMAIL_CHANGE_LINKS[^=]+=\s*&\[(.*?)\];')
    for prefix in ("/", *re.findall(r'strip_prefix\("([^"]+)"\)', redirect)):
        for link in strings(links):
            for method in METHODS:
                add(f"{prefix}{link}{{token}}", method, [item])


def inventory(files, permissions):
    rows = {}
    for file, source, offset, path, handler in route_calls(files):
        if file == REDIRECTS:
            continue  # Only tests use this router. The portal mounts the site fallback.
        line = source.count("\n", 0, offset) + 1
        try:
            for url, expression, permission in path_variants(files, file, source, offset, path, handler):
                for method, dispatch in handlers(expression).items():
                    listener, guard = guard_for(files, file, url, dispatch, permission, permissions)
                    profile = None
                    if (file == "crates/web/src/entry_points.rs" and
                            url.split("/", 2)[-1] in {"start", "download"}):
                        profile = "web-entry-embedding"
                    if file == "crates/web/src/observability.rs" and url == "/metrics":
                        profile = "metrics-token"
                    if file == "crates/payments/src/coin_http.rs" and url.startswith("/native-account/coin-checkout/"):
                        profile = "unavailable" if expression.startswith("any(") else "configured"
                        guard = {"kind": "anonymous" if profile == "unavailable" else "logged-in"}
                    if file == "crates/bazaar/src/items/web.rs":
                        unavailable = re.search(rf'\b{dispatch}\(unavailable\)', expression)
                        profile = "bazaar-unavailable" if unavailable else "bazaar-qualified-embedding"
                        logged_in = not unavailable and (dispatch == "post" or url.endswith("/new"))
                        guard = {"kind": "logged-in" if logged_in else "anonymous"}
                    if file == "crates/bazaar/src/game/runtime/browser.rs" and url.startswith("/{locale}/bazaar/items"):
                        profile = "bazaar-runtime"
                    row = rows.setdefault((listener, url, method), {
                        "listener": listener, "path": url, "method": method.upper(),
                        "registrations": []
                    })
                    item = {"source": f"{file}:{line}", "guard": guard}
                    if method != dispatch:
                        item["implicitFrom"] = dispatch.upper()
                    if profile:
                        item["profile"] = profile
                    refusal = refusal_for(files, listener, file, url)
                    if refusal:
                        item["refusal"] = refusal
                    row["registrations"].append(item)
        except (AttributeError, KeyError, StopIteration, ValueError) as error:
            raise ValueError(f"{file}:{line}: {path}: {error}") from error
    if REDIRECTS in files:
        add_site_fallback(files, rows)
    return [rows[key] for key in sorted(rows)]


def current_inventory():
    files = dict(sources())
    roles, permissions = role_catalog()
    return {"roles": roles, "routes": inventory(files, permissions)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    result = current_inventory()
    groups, _ = collect_coverage(result)
    cases = generate_cases(result, existing_cells(result, groups))
    outputs = [(OUTPUT, result), (CASE_OUTPUT, cases)]
    for path, data in outputs:
        generated = json.dumps(data, indent=2) + "\n"
        if args.check:
            if not path.is_file() or path.read_text() != generated:
                parser.exit(1, f"{path.name} is stale; rerun {Path(__file__).name}\n")
        else:
            path.write_text(generated)
    if args.check:
        return subprocess.run(
            [sys.executable, str(OUTPUT.with_name("check_coverage.py")), "--summary"]
        ).returncode
    return 0


if __name__ == "__main__":
    sys.exit(main())
