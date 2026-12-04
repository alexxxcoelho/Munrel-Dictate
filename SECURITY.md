# Security policy

## Supported versions

| Version | Supported |
|---|---|
| 0.1.x (current) | Yes, until 0.2.0 ships |
| anything older | No |

Security fixes land on `main` and in the newest release. There are no
long-term-support branches.

## Report a vulnerability privately

**Do not open a public issue, and do not post details in a discussion.**

Email hello@munrel.com with:

- the version and platform (v0.1.0 is released for macOS on Apple silicon
  only),
- what an attacker gains,
- the steps to reproduce, ideally minimal,
- whether the issue is already public anywhere.

If you prefer, use GitHub's private vulnerability reporting on the repository
(Security → Advisories → Report a vulnerability).

You will get an acknowledgement within **5 working days**. We aim to ship a fix
or a mitigation within **90 days** of a confirmed report, and we will credit you
in the advisory unless you ask us not to.

We do not run a paid bounty programme. We will not pursue legal action against
good-faith research that stays within the scope below and does not touch other
people's data.

## Scope

The scope is **Munrel Dictate on your own machine**: everything in this
repository, plus the build artifacts we publish (for now the macOS `.dmg`).

In scope:

- the local HTTP/IPC surface between the Slint UI and the Rust backend;
- the global keyboard hook and text-injection path;
- the model download and verification path (checksum, path traversal, file
  permissions);
- the local data store and what it exposes to other local users;
- privilege boundaries: anything that lets a non-root local process escalate;
- supply chain: a dependency or build step we trust that should not be trusted;
- accidentally shipping a secret or a user's data in a release artifact.

Out of scope:

- the Munrel website, gateway, account system and cloud services — report those
  through the same address, but they are separate systems;
- attacks requiring an already-compromised machine, root, or physical access;
- denial of service by feeding a malicious audio file to the local model
  (report it anyway if it escapes the model process);
- missing hardening headers, "best practice" reports without a concrete impact;
- social engineering of maintainers.

## What we will do

We confirm the report, tell you what we intend to do and when, and publish an
advisory with the fix. If you need a CVE, ask and we will request one.

## No secrets in the repository

The public repository must never contain a build secret. Signing certificates,
notarisation credentials and API tokens live in GitHub Actions secrets only; CI
runs a secret scan on every push. If you find a secret in the tree or in a
release artifact, treat it as a vulnerability and email us — do not open an
issue with the value in it.
