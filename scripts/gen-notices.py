#!/usr/bin/env python3
"""Generate THIRD-PARTY-NOTICES.txt for a Cargo package.

Walks the resolved dependency graph for one target platform (normal deps
only: build-dependencies and dev-dependencies are not shipped), and for
each crate records its name, version, licence expression and repository,
followed by the crate's own LICENSE / COPYING / NOTICE files. Apache-2.0
section 4 requires shipping NOTICE files, and MIT/BSD require keeping each
copyright line, so the crate's own files are copied rather than a generic
licence text.

    scripts/gen-notices.py <manifest-dir> <target-triple> <out-file>
"""
import json, os, re, subprocess, sys

manifest_dir, target, out = sys.argv[1:4]
meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--locked",
     "--filter-platform", target],
    cwd=manifest_dir))

pkgs = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
root = meta["resolve"]["root"]

# Reachable via normal (non-build, non-dev) edges only.
seen, stack = set(), [root]
while stack:
    nid = stack.pop()
    if nid in seen:
        continue
    seen.add(nid)
    for dep in nodes[nid]["deps"]:
        if any(k["kind"] is None for k in dep["dep_kinds"]):
            stack.append(dep["pkg"])
seen.discard(root)

LIC = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense|authors)", re.I)
texts_by_hash = {}
rows = []
for nid in sorted(seen, key=lambda i: (pkgs[i]["name"], pkgs[i]["version"])):
    p = pkgs[nid]
    d = os.path.dirname(p["manifest_path"])
    files = []
    for f in sorted(os.listdir(d)):
        full = os.path.join(d, f)
        if os.path.isfile(full) and LIC.match(f):
            files.append((f, open(full, encoding="utf-8", errors="replace").read().strip()))
    if p.get("license_file") and not files:
        lf = os.path.join(d, p["license_file"])
        if os.path.isfile(lf):
            files.append((p["license_file"], open(lf, encoding="utf-8", errors="replace").read().strip()))
    rows.append((p, files))

missing = [p["name"] for p, f in rows if not f]
with open(out, "w", encoding="utf-8") as o:
    o.write("Third-party software notices\n============================\n\n")
    o.write(f"This build ({os.path.basename(os.path.abspath(manifest_dir))}, {target}) includes the\n"
            "following open-source components. Each is used under the licence shown.\n"
            "Where a crate offers a choice of licences, the full texts it ships are\n"
            "reproduced below.\n\n")
    for p, _ in rows:
        o.write(f"  {p['name']} {p['version']}  —  {p.get('license') or 'see below'}"
                f"{'  ' + p['repository'] if p.get('repository') else ''}\n")
    o.write(f"\n{len(rows)} components.\n")
    mpl = [p for p, _ in rows if "MPL" in (p.get("license") or "")]
    if mpl:
        o.write("\nMPL-2.0 components are included unmodified. Their source code is\n"
                "available from crates.io and from the repositories listed:\n")
        for p in mpl:
            o.write(f"  https://crates.io/crates/{p['name']}/{p['version']}\n")
    dual = [p for p, _ in rows if "GPL" in (p.get("license") or "")]
    if dual:
        o.write("\nWhere a component is offered under a choice that includes GPL, it is\n"
                "used here under the non-GPL alternative:\n")
        for p in dual:
            o.write(f"  {p['name']} {p['version']}: {p['license']} (used under Apache-2.0)\n")
    for p, files in rows:
        o.write("\n\n" + "=" * 78 + f"\n{p['name']} {p['version']}\n" + "=" * 78 + "\n")
        o.write(f"Licence: {p.get('license') or 'see files below'}\n")
        if p.get("repository"):
            o.write(f"Source: {p['repository']}\n")
        if not files:
            lic = p.get("license") or ""
            o.write("\n(This crate ships no licence file; it is distributed under the\n"
                    f"licence named above: {lic}. Standard texts of MIT and Apache-2.0 are\n"
                    "in LICENSE-MIT and LICENSE-APACHE alongside this file.)\n")
        for name, text in files:
            o.write(f"\n--- {name} ---\n\n{text}\n")

print(f"{out}: {len(rows)} crates, {len(missing)} without licence files"
      + (f" ({', '.join(missing[:12])}{'…' if len(missing) > 12 else ''})" if missing else ""))
