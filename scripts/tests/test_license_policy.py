# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
"""Tests of scripts/license_policy.py: SPDX semantics and graph walking.

    python3 -I scripts/tests/test_license_policy.py
"""

import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

import license_policy as policy  # noqa: E402


def ok(expression):
    return policy.check_expression(expression)[0]


class Expressions(unittest.TestCase):
    def test_or_needs_one_allowed_alternative(self):
        # r-efi: LGPL-2.1-or-later alone would also do, MIT is chosen.
        self.assertTrue(ok("MIT OR Apache-2.0 OR LGPL-2.1-or-later"))
        self.assertTrue(ok("MIT OR GPL-2.0-only"))
        self.assertFalse(ok("GPL-2.0-only OR SSPL-1.0"))

    def test_and_needs_every_term(self):
        self.assertTrue(ok("Apache-2.0 AND ISC"))  # ring
        self.assertFalse(ok("MIT AND GPL-2.0-only"))
        self.assertFalse(ok("MIT AND LicenseRef-Unknown"))

    def test_precedence_and_parentheses(self):
        self.assertTrue(ok("(MIT OR Apache-2.0) AND Unicode-3.0"))  # unicode-ident
        # AND binds tighter: MIT OR (GPL-2.0-only AND ISC) -> MIT is enough.
        self.assertTrue(ok("MIT OR GPL-2.0-only AND ISC"))
        # (MIT OR GPL-2.0-only) AND SSPL-1.0 -> fails on SSPL.
        self.assertFalse(ok("(MIT OR GPL-2.0-only) AND SSPL-1.0"))

    def test_with_exception(self):
        self.assertTrue(ok("Apache-2.0 WITH LLVM-exception OR MIT"))
        self.assertTrue(ok("Apache-2.0 WITH LLVM-exception"))
        self.assertFalse(ok("GPL-2.0-only WITH Classpath-exception-2.0"))
        self.assertFalse(ok("MIT WITH Some-unknown-exception"))
        self.assertEqual(policy.check_expression("Apache-2.0 WITH LLVM-exception")[1],
                         ["Apache-2.0 WITH LLVM-exception"])

    def test_data_licence_of_root_certificates(self):
        self.assertTrue(ok("CDLA-Permissive-2.0"))  # webpki-root-certs, webpki-roots

    def test_slint_uses_its_gpl_option(self):
        expression = "GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0"
        good, chosen, _ = policy.check_expression(expression)
        self.assertTrue(good)
        self.assertEqual(chosen, ["GPL-3.0-only"])

    def test_munrel_crates_are_distributed_under_the_agpl(self):
        good, chosen, _ = policy.check_expression("AGPL-3.0-only OR LicenseRef-Munrel-Commercial")
        self.assertTrue(good)
        self.assertEqual(chosen, ["AGPL-3.0-only"])

    def test_denied_and_unknown(self):
        self.assertFalse(ok("AGPL-3.0-or-later"))
        self.assertFalse(ok("BUSL-1.1"))
        self.assertFalse(ok("LicenseRef-Proprietary"))
        self.assertFalse(ok("Beerware"))
        # sqlcipher-src
        self.assertTrue(ok("MIT AND BSD-3-Clause AND blessing AND WTFPL"))

    def test_legacy_slash_and_plus(self):
        self.assertTrue(ok("MIT/Apache-2.0"))
        self.assertTrue(ok("LGPL-2.1+ OR MIT"))

    def test_malformed(self):
        for expression in ("", "MIT OR", "(MIT", "MIT)", "AND MIT", "MIT WITH"):
            self.assertFalse(ok(expression), expression)


class AboutConfig(unittest.TestCase):
    def test_cargo_about_accepts_exactly_the_policy(self):
        import tomllib
        path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "about.toml")
        with open(path, "rb") as handle:
            about = tomllib.load(handle)
        self.assertEqual(sorted(about["accepted"]), sorted(policy.ALLOWED))
        self.assertEqual(len(about["accepted"]), len(set(about["accepted"])))
        self.assertTrue(about["private"]["ignore"])
        self.assertTrue(about["ignore-dev-dependencies"])
        # cargo-about syntax, not cargo-deny's.
        self.assertNotIn("licenses", about)


def package(name, licence, pid=None):
    return {"id": pid or name, "name": name, "version": "1.0.0", "license": licence}


def edge(target, kind=None):
    return {"pkg": target, "dep_kinds": [{"kind": kind}]}


class Graph(unittest.TestCase):
    def metadata(self):
        return {
            "packages": [
                package("app", "AGPL-3.0-only OR LicenseRef-Munrel-Commercial"),
                package("engine", "AGPL-3.0-only OR LicenseRef-Munrel-Commercial"),
                package("r-efi", "MIT OR Apache-2.0 OR LGPL-2.1-or-later"),
                package("builder", "MIT"),
                package("test-only", "GPL-2.0-only"),
                package("unrelated", None),
            ],
            "workspace_members": ["app", "engine", "unrelated"],
            "resolve": {
                "root": None,
                "nodes": [
                    {"id": "app", "deps": [edge("engine"), edge("test-only", "dev"), edge("builder", "build")]},
                    {"id": "engine", "deps": [edge("r-efi")]},
                    {"id": "r-efi", "deps": []},
                    {"id": "builder", "deps": []},
                    {"id": "test-only", "deps": []},
                    {"id": "unrelated", "deps": []},
                ],
            },
        }

    def test_only_shipped_packages_are_judged(self):
        names = sorted(p["name"] for p in policy.shipped_packages(self.metadata(), "app"))
        self.assertEqual(names, ["app", "builder", "engine", "r-efi"])
        inventory, failures = policy.run(self.metadata(), "app")
        self.assertEqual(failures, [])
        self.assertIn("MIT", inventory)
        self.assertEqual(len(inventory["AGPL-3.0-only"]), 2)

    def test_a_shipped_crate_without_licence_fails(self):
        metadata = self.metadata()
        metadata["packages"][1]["license"] = None
        _, failures = policy.run(metadata, "app")
        self.assertEqual([f[0] for f in failures], ["engine 1.0.0"])

    def test_a_denied_shipped_dependency_fails(self):
        metadata = self.metadata()
        metadata["resolve"]["nodes"][1]["deps"].append(edge("test-only"))
        _, failures = policy.run(metadata, "app")
        self.assertEqual([f[0] for f in failures], ["test-only 1.0.0"])


if __name__ == "__main__":
    unittest.main(verbosity=1)
