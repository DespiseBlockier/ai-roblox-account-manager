"""Writes third-party/RustCrates.txt: every crate linked into the Windows build, with its license
and, where the crate ships one, its license text. Run from rust/: python tools/third_party.py"""
import json, os, subprocess, sys

meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--filter-platform", "x86_64-pc-windows-msvc"]))
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
root = next(p["id"] for p in meta["packages"] if p["name"] == "ram-app")
seen, stack = set(), [root]
while stack:
    pid = stack.pop()
    if pid in seen:
        continue
    seen.add(pid)
    for dep in nodes[pid]["deps"]:
        if any(k["kind"] is None for k in dep["dep_kinds"]):  # normal deps only: what ships in the EXE
            stack.append(dep["pkg"])

texts = {}  # identical license texts are printed once at the end
out = ["Rust crates compiled into RobloxAccountManager.exe", "=" * 50, ""]
for pid in sorted(seen, key=lambda i: (packages[i]["name"], packages[i]["version"])):
    p = packages[pid]
    if p["source"] is None:
        continue
    out.append(f"{p['name']} {p['version']}")
    out.append(f"  License: {p.get('license') or 'see license file'}")
    if p.get("repository"):
        out.append(f"  Source: {p['repository']}")
    folder = os.path.dirname(p["manifest_path"])
    for name in sorted(os.listdir(folder)):
        upper = name.upper()
        if upper.startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE")) and os.path.isfile(os.path.join(folder, name)):
            with open(os.path.join(folder, name), encoding="utf-8", errors="replace") as f:
                text = f.read().strip()
            key = " ".join(text.split())
            number = texts.setdefault(key, (len(texts) + 1, text))[0]
            out.append(f"  {name}: license text #{number} below")
    out.append("")
out += ["", "License texts", "=" * 50, ""]
for number, text in sorted(texts.values()):
    out += [f"--- #{number} ---", text, ""]
with open(os.path.join("third-party", "RustCrates.txt"), "w", encoding="utf-8", newline="\r\n") as f:
    f.write("\n".join(out))
print(f"{len(seen) - 1} crates")
