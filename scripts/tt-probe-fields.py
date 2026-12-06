#!/usr/bin/env python3
"""Print the *shape* of TroopTrack user records: field names, types and fill counts, never values.

Used to find out whether the API exposes households or parent/child links.

    python3 scripts/tt-probe-fields.py

Reads TT_PARTNER_TOKEN (and optional TT_BASE_URL) from the environment or ./.env, and asks for
your TroopTrack username and password (or takes TT_USERNAME / TT_PASSWORD). Nothing is stored.
"""
import getpass
import json
import os
import re
import sys
import urllib.error
import urllib.request
from collections import Counter, defaultdict

DEFAULT_BASE = "https://shakertroop15.trooptrack.com/api"
INTERESTING = re.compile(r"household|family|parent|child|guardian|relat|sibling|member_of|account", re.I)


def dotenv(path=".env"):
    out = {}
    try:
        with open(path) as f:
            for line in f:
                m = re.match(r"\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*?)\s*$", line)
                if m and not line.lstrip().startswith("#"):
                    out[m.group(1)] = m.group(2).strip("'\"")
    except OSError:
        pass
    return out


def call(base, method, path, headers):
    req = urllib.request.Request(base + path, method=method, headers={"Accept": "application/json", **headers})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return json.loads(r.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        sys.exit(f"{method} {path} -> HTTP {e.code}")


def kind(v):
    if v is None:
        return "null"
    if isinstance(v, bool):
        return "bool"
    if isinstance(v, (int, float)):
        return "number"
    if isinstance(v, str):
        return "string" if v.strip() else "empty-string"
    if isinstance(v, list):
        return "list"
    return "object"


def shape(v, prefix, acc):
    """Record the type of every key path under v. Lists are merged across their items."""
    if isinstance(v, dict):
        for k, x in v.items():
            p = f"{prefix}.{k}" if prefix else k
            acc[p][kind(x)] += 1
            shape(x, p, acc)
    elif isinstance(v, list):
        for x in v:
            shape(x, prefix + "[]", acc)


def report(title, records):
    acc = defaultdict(Counter)
    for r in records:
        shape(r, "", acc)
    print(f"\n== {title} ({len(records)} record{'s' if len(records) != 1 else ''}) ==")
    for path in sorted(acc):
        types = ", ".join(f"{t} x{n}" for t, n in acc[path].most_common())
        flag = "   <-- look here" if INTERESTING.search(path) else ""
        print(f"  {path}: {types}{flag}")


def find_list(v):
    if isinstance(v, list):
        return v
    if isinstance(v, dict):
        for k in ("users", "members", "data"):
            if isinstance(v.get(k), list):
                return v[k]
    return []


def main():
    env = {**dotenv(), **os.environ}
    partner = env.get("TT_PARTNER_TOKEN") or sys.exit("TT_PARTNER_TOKEN is not set (environment or ./.env)")
    base = (env.get("TT_BASE_URL") or DEFAULT_BASE).rstrip("/")
    username = env.get("TT_USERNAME") or input("TroopTrack username: ")
    password = env.get("TT_PASSWORD") or getpass.getpass("TroopTrack password: ")

    auth = call(base, "POST", "/v1/tokens", {"X-Partner-Token": partner, "X-Username": username, "X-User-Password": password})
    privs = find_list(auth)
    token = next((p.get("token") for p in privs if isinstance(p, dict) and p.get("token")), None) or sys.exit("no user token in the sign-in response")
    h = {"X-Partner-Token": partner, "X-User-Token": token}

    listing = call(base, "GET", "/v1/users", h)
    print("GET /v1/users top level:", kind(listing), sorted(listing) if isinstance(listing, dict) else "")
    users = [u for u in find_list(listing) if isinstance(u, dict)]
    report("GET /v1/users, all records merged", users)

    # How households would group people, as counts only.
    for key in sorted({k for u in users for k in u if INTERESTING.search(k)}):
        vals = [json.dumps(u.get(key), sort_keys=True) for u in users if u.get(key) not in (None, "", [], {})]
        sizes = Counter(Counter(vals).values())
        print(f"\n  '{key}': set on {len(vals)}/{len(users)} users, {len(set(vals))} distinct values; "
              f"group sizes (members: groups) = {dict(sorted(sizes.items()))}")

    def uid(u):
        return u.get("user_id", u.get("id"))

    for label, want in (("a youth", True), ("an adult", False)):
        u = next((u for u in users if u.get("scout") is want and uid(u) is not None), None)
        if u is None:
            print(f"\n(no {label[2:]} with a 'scout' flag found; skipping the detail request)")
            continue
        detail = call(base, "GET", f"/v1/users/{uid(u)}", h)
        report(f"GET /v1/users/{{id}} for {label}", [detail])

    me = call(base, "GET", "/v1/tokens/my_basic_info", h)
    report("GET /v1/tokens/my_basic_info", [me])
    print("\nDone. Only field names and types were printed; paste this output back.")


if __name__ == "__main__":
    main()
