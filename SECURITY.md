# Security

## Reporting a vulnerability

Please report privately rather than opening a public issue: use GitHub's
[Report a vulnerability](https://github.com/odtboun/app-harness/security/advisories/new)
form in the Security tab. If that is unavailable, email **omer@leftspin.ai** with `security` in
the subject.

Include the affected version or commit, what an attacker can do, and the smallest reproduction
you have. You will get an acknowledgement within 48 hours, and a fix or a mitigation plan within
14 days for anything that affects tenant isolation, provider-key handling, the ledger, or
self-hosted deployments.

## In scope

This repository is the App Harness service and its deployment files. The SDK lives in
[odtboun/app-sdk](https://github.com/odtboun/app-sdk) and has its own `SECURITY.md`.

Things worth reporting: escaping a tenant's row-level-security scope, reading another user's
runs, memory, artifacts or ledger entries, getting a stored provider key back out, forging an
approval or a signed tool webhook, bypassing a quota or the per-app rate limiter, and anything
that lets one app's run affect another's.

## Supported versions

The tip of `main` is the only supported version. There are no backports while the project is
pre-1.0.
