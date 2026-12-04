# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
"""Licence policy of Munrel Dictate.

Reads `cargo metadata` output, keeps the packages the application actually
links (normal and build dependencies reachable from the root package; dev
dependencies are not shipped), evaluates each SPDX licence expression and fails
when one cannot be satisfied by the allowlist.

SPDX semantics:
  * `A OR B`  — satisfied when at least one alternative is allowed (we may
    choose the licence we distribute under);
  * `A AND B` — satisfied only when every term is allowed;
  * `A WITH E` — the licence A plus an exception E: allowed when A is allowed
    and E is a known permissive exception;
  * `AND` binds tighter than `OR`; parentheses group; `A+` means "A or later".

Usage (called by scripts/check-license-policy.sh):
  python3 -I license_policy.py [--quiet] [--json] [--root NAME] METADATA.json
"""

import json
import sys

# Licences the AGPL-3.0-only product may link and redistribute.
ALLOWED = {
    "AGPL-3.0-only",
    "GPL-3.0-only",
    "GPL-3.0-or-later",
    "LGPL-3.0-only",
    "LGPL-3.0-or-later",
    "LGPL-2.1-or-later",
    "MIT",
    "MIT-0",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "0BSD",
    "ISC",
    "MPL-2.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "Zlib",
    "CC0-1.0",
    "Unlicense",
    "BSL-1.0",
    "bzip2-1.0.6",
    "CDLA-Permissive-2.0",
    # sqlcipher-src (bundled SQLCipher/SQLite): SQLite's public-domain
    # "blessing" and the WTFPL, both permissive and GPL-compatible.
    "blessing",
    "WTFPL",
    # Fonts ship as separate files under the OFL, they are not linked in.
    "OFL-1.1",
}

# Exceptions that only add permissions to the licence they follow.
ALLOWED_EXCEPTIONS = {"LLVM-exception"}

# Munrel's own options: the product and its engine crates declare
# "AGPL-3.0-only OR LicenseRef-Munrel-Commercial". The AGPL alternative is what
# is distributed; the commercial one is never needed to satisfy the policy.
OWN_REFS = {"LicenseRef-Munrel-Commercial"}

# Explicitly refused, with the reason we give.
DENIED = {
    "GPL-2.0-only": "GPLv2-only cannot be combined with AGPLv3",
    "GPL-2.0": "GPLv2-only cannot be combined with AGPLv3",
    "LGPL-2.1-only": "LGPLv2.1-only cannot be relicensed under GPLv3 terms",
    "AGPL-3.0": "unversioned AGPL: pin AGPL-3.0-only",
    "AGPL-3.0-or-later": "this project is AGPL-3.0-only on purpose",
    "SSPL-1.0": "server-side public licence, not OSI-approved, incompatible",
    "BUSL-1.1": "source-available, not open source, incompatible",
    "CC-BY-NC-4.0": "non-commercial, incompatible with an open-source release",
    "CC-BY-NC-SA-4.0": "non-commercial, incompatible with an open-source release",
    "UNLICENSED": "no licence granted",
    "Commons-Clause": "proprietary add-on to a permissive licence",
    "JSON": "the JSON licence restricts use ('Good, not Evil'), incompatible",
}


class ParseError(ValueError):
    pass


def tokenize(expression):
    return expression.replace("(", " ( ").replace(")", " ) ").split()


def parse(expression):
    """Parse an SPDX expression into a tree.

    Nodes: ("lic", id), ("with", id, exception), ("and", [nodes]),
    ("or", [nodes]). A legacy `/` separator (old crates) is read as OR.
    """
    if not expression or not expression.strip():
        raise ParseError("empty expression")
    tokens = tokenize(expression.replace("/", " OR "))
    position = 0

    def peek():
        return tokens[position] if position < len(tokens) else None

    def take():
        nonlocal position
        token = peek()
        position += 1
        return token

    def parse_or():
        nodes = [parse_and()]
        while peek() == "OR":
            take()
            nodes.append(parse_and())
        return nodes[0] if len(nodes) == 1 else ("or", nodes)

    def parse_and():
        nodes = [parse_with()]
        while peek() == "AND":
            take()
            nodes.append(parse_with())
        return nodes[0] if len(nodes) == 1 else ("and", nodes)

    def parse_with():
        node = parse_atom()
        if peek() == "WITH":
            take()
            exception = take()
            if exception is None or exception in ("(", ")", "AND", "OR", "WITH"):
                raise ParseError(f"WITH needs an exception in `{expression}`")
            if node[0] != "lic":
                raise ParseError(f"WITH must follow a licence in `{expression}`")
            node = ("with", node[1], exception)
        return node

    def parse_atom():
        token = take()
        if token is None:
            raise ParseError(f"unexpected end of `{expression}`")
        if token == "(":
            node = parse_or()
            if take() != ")":
                raise ParseError(f"unbalanced parenthesis in `{expression}`")
            return node
        if token in (")", "AND", "OR", "WITH"):
            raise ParseError(f"unexpected `{token}` in `{expression}`")
        return ("lic", token)

    tree = parse_or()
    if peek() is not None:
        raise ParseError(f"unexpected `{peek()}` in `{expression}`")
    return tree


def judge_licence(identifier):
    """(ok, reason) for one licence identifier."""
    base = identifier[:-1] if identifier.endswith("+") else identifier
    if base in DENIED:
        return False, DENIED[base]
    if base in ALLOWED or identifier in ALLOWED:
        return True, ""
    if base in OWN_REFS:
        return True, ""
    if base.startswith("LicenseRef-"):
        return False, f"custom licence reference `{base}`"
    return False, f"licence `{base}` is not on the allowlist"


def evaluate(tree):
    """(ok, chosen terms, reasons). `chosen` lists the terms the build is
    distributed under; `reasons` explains a failure."""
    kind = tree[0]
    if kind == "lic":
        ok, reason = judge_licence(tree[1])
        return ok, [tree[1]] if ok else [], [] if ok else [reason]
    if kind == "with":
        ok, reason = judge_licence(tree[1])
        if not ok:
            return False, [], [reason]
        if tree[2] not in ALLOWED_EXCEPTIONS:
            return False, [], [f"exception `{tree[2]}` is not on the allowlist"]
        return True, [f"{tree[1]} WITH {tree[2]}"], []
    if kind == "and":
        chosen, reasons = [], []
        for node in tree[1]:
            ok, terms, why = evaluate(node)
            chosen += terms
            reasons += why
        return (not reasons), chosen if not reasons else [], reasons
    if kind == "or":
        reasons = []
        candidates = []
        for node in tree[1]:
            ok, terms, why = evaluate(node)
            if ok:
                candidates.append(terms)
            else:
                reasons += why
        if not candidates:
            return False, [], reasons
        # Prefer an alternative that needs no Munrel-specific reference.
        candidates.sort(key=lambda terms: any(t in OWN_REFS for t in terms))
        return True, candidates[0], []
    raise ParseError(f"unknown node {kind}")


def check_expression(expression):
    """(ok, chosen terms, reasons) for an SPDX expression string."""
    try:
        return evaluate(parse(expression))
    except ParseError as error:
        return False, [], [str(error)]


def shipped_packages(metadata, root_name=None):
    """Packages reachable from the root through normal and build edges."""
    packages = {pkg["id"]: pkg for pkg in metadata["packages"]}
    resolve = metadata.get("resolve") or {}
    nodes = {node["id"]: node for node in resolve.get("nodes") or []}
    if root_name:
        roots = [pid for pid, pkg in packages.items() if pkg["name"] == root_name]
    elif resolve.get("root"):
        roots = [resolve["root"]]
    else:
        roots = list(metadata.get("workspace_members") or [])
    if not roots or not nodes:
        return [packages[pid] for pid in roots] if roots else list(packages.values())
    seen, todo = set(), list(roots)
    while todo:
        pid = todo.pop()
        if pid in seen:
            continue
        seen.add(pid)
        for dep in (nodes.get(pid) or {}).get("deps") or []:
            kinds = [k.get("kind") for k in dep.get("dep_kinds") or [{"kind": None}]]
            if any(kind in (None, "build") for kind in kinds):
                todo.append(dep["pkg"])
    return [packages[pid] for pid in sorted(seen) if pid in packages]


def run(metadata, root_name=None):
    """(inventory, failures) for the shipped dependency graph."""
    inventory, failures = {}, []
    for pkg in shipped_packages(metadata, root_name):
        label = f"{pkg['name']} {pkg['version']}"
        expression = pkg.get("license")
        if not expression:
            failures.append((label, "<none>", "no `license` field (a Munrel crate must declare "
                                              "\"AGPL-3.0-only OR LicenseRef-Munrel-Commercial\")"))
            continue
        ok, chosen, reasons = check_expression(expression)
        if not ok:
            failures.append((label, expression, "; ".join(reasons)))
            continue
        for term in chosen:
            inventory.setdefault(term, []).append(label)
    return inventory, failures


def main(argv):
    quiet = "--quiet" in argv
    as_json = "--json" in argv
    root_name = None
    rest = []
    iterator = iter(argv)
    for arg in iterator:
        if arg == "--root":
            root_name = next(iterator, None)
        elif arg not in ("--quiet", "--json"):
            rest.append(arg)
    if len(rest) != 1:
        print("usage: license_policy.py [--quiet] [--json] [--root NAME] METADATA.json", file=sys.stderr)
        return 2
    with open(rest[0], "r", encoding="utf-8") as handle:
        metadata = json.load(handle)
    inventory, failures = run(metadata, root_name)

    if as_json:
        print(json.dumps({
            "ok": not failures,
            "inventory": {k: sorted(v) for k, v in sorted(inventory.items())},
            "failures": [{"package": p, "expression": e, "reason": r} for p, e, r in failures],
        }, indent=2))
    elif not quiet:
        print()
        print("licence inventory (licence each crate is distributed under)")
        print("------------------------------------------------------------")
        for term in sorted(inventory, key=str.lower):
            print(f"  {term:<36} {len(inventory[term]):>3} crate(s)")
        print()

    if failures:
        if not as_json:
            print("LICENCE POLICY FAILURE", file=sys.stderr)
            for label, expression, reason in failures:
                print(f"  {label}: {expression} — {reason}", file=sys.stderr)
            print("Fix the dependency, or argue for it in about.toml and in the PR.", file=sys.stderr)
        return 1
    if not as_json:
        print("licence policy: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
