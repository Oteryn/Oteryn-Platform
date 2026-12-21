#!/usr/bin/env python3
"""Reject mutable external image references in tracked Dockerfiles and Compose files."""

import argparse
import re
import shlex
import subprocess
import sys
from pathlib import Path

PIN = re.compile(r"[^@\s$'\"\\]+@sha256:[0-9a-f]{64}\Z")
VARIABLE = re.compile(r"\$(?:\{([a-zA-Z_][a-zA-Z_0-9]*)\}|([a-zA-Z_][a-zA-Z_0-9]*))")
COMPOSE_FILE = re.compile(r"(?:.*[.-])?compose(?:[.-].*)?\.ya?ml")
COMPOSE_IMAGE = re.compile(r"""(?:^|[\s{,])["']?image["']?\s*:(?:\s+(.*))?$""")
COMPOSE_VARIABLE = re.compile(r"\$\{[a-zA-Z_][a-zA-Z_0-9]*(?::?\?[^{}]*)?\}")
# Built or loaded on the host by the deploy tooling, never pulled by tag.
LOCAL_IMAGES = {"oteryn-actions-runner", "oteryn-edge", "oteryn-game", "oteryn-portal"}
HEREDOC = re.compile(r"""^\d*<<(-?)(?:'([^']+)'|"([^"]+)"|([^<'"\s]+))$""")


def instructions(source):
    escape = "\\"
    directives = True
    pending = ""
    heredocs = []
    for number, raw in enumerate(source.removeprefix("\ufeff").splitlines(), 1):
        if heredocs:
            strip_tabs, delimiter = heredocs[0]
            if (raw.lstrip("\t") if strip_tabs else raw) == delimiter:
                heredocs.pop(0)
            continue

        line = raw.lstrip()
        if directives:
            directive = re.fullmatch(
                r"#\s*(syntax|escape|check)\s*=\s*(\S.*)", line, re.IGNORECASE
            )
            if directive:
                if directive[1].lower() == "escape" and directive[2].strip() in ("\\", "`"):
                    escape = directive[2].strip()
                continue
            directives = False
        if not line or line.startswith("#"):
            continue
        if not pending:
            start = number
        trimmed = raw.rstrip(" \t")
        if trimmed.endswith(escape) and not trimmed.endswith(escape * 2):
            pending += trimmed[:-1]
            continue

        command, *rest = (pending + raw).strip().split(maxsplit=1)
        pending = ""
        arguments = rest[0] if rest else ""
        yield start, command.upper(), arguments
        if command.upper() == "ONBUILD" and arguments:
            command, *rest = arguments.split(maxsplit=1)
            arguments = rest[0] if rest else ""
        if command.upper() in {"RUN", "COPY", "ADD"} and "<<" in arguments:
            # Docker heredoc delimiters are tokens, including quoted delimiters.
            for token in shlex.split(arguments, posix=False):
                match = HEREDOC.fullmatch(token)
                if match:
                    heredocs.append((bool(match[1]), next(part for part in match.groups()[1:] if part)))
    if pending or heredocs:
        raise ValueError("unterminated Dockerfile instruction or heredoc")


def expand(reference, defaults):
    return VARIABLE.sub(lambda match: defaults.get(match[1] or match[2], "$"), reference)


def problems(source):
    defaults = {}
    stages = set()
    saw_from = False
    for line, command, arguments in instructions(source):
        if command == "ARG" and not saw_from:
            for declaration in shlex.split(arguments):
                name, equals, value = declaration.partition("=")
                if equals:
                    defaults[name] = expand(value, defaults)
            continue
        if command != "FROM":
            continue

        saw_from = True
        tokens = arguments.split()
        if tokens and tokens[0].startswith("--platform="):
            tokens.pop(0)
        if len(tokens) not in (1, 3) or (len(tokens) == 3 and tokens[1].lower() != "as"):
            yield line, "invalid FROM instruction"
            continue

        image = tokens[0]
        resolved = expand(image, defaults)
        if "$" in image:
            pinned_args = all(
                PIN.fullmatch(defaults.get(match[1] or match[2], ""))
                for match in VARIABLE.finditer(image)
            )
            valid = pinned_args and PIN.fullmatch(resolved)
        else:
            valid = image.lower() == "scratch" or image.lower() in stages or PIN.fullmatch(image)
        if not valid:
            yield line, f"FROM {image} must resolve to an image pinned by @sha256"
        if len(tokens) == 3:
            stages.add(tokens[2].lower())

    if not saw_from:
        yield 1, "missing FROM instruction"


def compose_problems(source):
    for line, raw in enumerate(source.splitlines(), 1):
        if raw.lstrip().startswith("#"):
            continue
        match = COMPOSE_IMAGE.search(raw)
        if not match:
            continue
        image = re.sub(r"\s+#.*$", "", match[1] or "").strip()
        if len(image) > 1 and image[0] == image[-1] and image[0] in "'\"":
            image = image[1:-1]
        name, separator, tag = image.partition(":")
        local = name in LOCAL_IMAGES and separator and re.fullmatch(r"[\w.-]+", tag)
        # A variable without a default is supplied by the deploy tooling.
        if not (local or PIN.fullmatch(image) or COMPOSE_VARIABLE.fullmatch(image)):
            yield line, f"image {image or '(empty)'} must be pinned by @sha256"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", type=Path, default=Path(__file__).resolve().parents[2])
    root = parser.parse_args().root
    tracked = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"])
    names = [Path(name) for name in tracked.decode().split("\0") if name]
    files = [
        name for name in names
        if name.name.startswith("Dockerfile") or "Dockerfile" in name.name.split(".")
    ]
    if not files:
        sys.exit("No tracked Dockerfiles found")
    composes = [name for name in names if COMPOSE_FILE.fullmatch(name.name)]
    failed = False
    for file, check in [(file, problems) for file in files] + [(file, compose_problems) for file in composes]:
        path = root / file
        try:
            if path.is_symlink():
                raise ValueError("must be a regular tracked file")
            for line, message in check(path.read_text(encoding="utf-8")):
                print(f"{file}:{line}: {message}", file=sys.stderr)
                failed = True
        except (OSError, ValueError) as error:
            print(f"{file}: {error}", file=sys.stderr)
            failed = True
    if failed:
        return 1
    print(f"Checked {len(files)} Dockerfiles and {len(composes)} Compose files: "
          "all external images are SHA-256 pinned.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
