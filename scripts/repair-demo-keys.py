#!/usr/bin/env python3
"""Make `.data/demo-apps.json` true again after a key rotation.

The seed writes that file once, when it creates an app; `harness secrets rotate`
updates the database only. The file is the handoff the docs tell a developer to
copy from, so a stale file is a documented command that answers 403. This rewrites
the hashes to match the file instead of deleting the app, so runs and users survive.
"""
import hashlib
import json
import subprocess
import sys


def main() -> int:
    path, db = sys.argv[1], sys.argv[2]
    apps = json.load(open(path))["apps"]
    repaired = []
    for app in apps:
        want = hashlib.sha256(app["secret_key"].encode()).hexdigest()
        row = subprocess.run(
            ["psql", "-tAc", f"select secret_key_hash || '|' || publishable_key from apps where id = '{app['id']}'", db],
            capture_output=True, text=True,
        ).stdout.strip()
        if "|" not in row:
            continue
        have_hash, have_pk = row.split("|", 1)
        if have_hash == want and have_pk == app["app_key"]:
            continue
        subprocess.run(
            ["psql", "-q", db, "-c",
             f"update apps set secret_key_hash = '{want}', publishable_key = '{app['app_key']}' where id = '{app['id']}'"],
            check=True,
        )
        repaired.append(app["slug"])
    if repaired:
        print(f"\u001b[2m▸ repaired stale demo keys: {', '.join(repaired)}\u001b[0m")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
