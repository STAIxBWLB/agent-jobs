#!/usr/bin/env python3
"""Collect target-specific linked notices and the vendored Rust distribution notice."""

import json
from pathlib import Path
import re
import subprocess
import sys

root = Path(__file__).resolve().parent.parent
target = sys.argv[1]


def cargo(*args):
    return subprocess.check_output(
        ["cargo", *args, "--locked", "--offline"], cwd=root, text=True
    )


rust = re.search(r'channel = "(.+)"', (root / "rust-toolchain.toml").read_text())[1]
notice = root / "licenses" / f"rust-standard-library-{rust}"
if not notice.is_file():
    sys.exit(f"Add the Rust standard library notice at licenses/{notice.name}")
notices = {notice.read_text(encoding="utf-8"): [f"Rust standard library {rust}"]}
packages = {(p["name"], "v" + p["version"]): p for p in
            json.loads(cargo("metadata", "--format-version", "1", "--filter-platform", target))["packages"]}
tree = cargo("tree", "-p", "ajob", "-e", "normal,no-proc-macro", "--target", target,
             "--prefix", "none", "--format", "{p}")
for crate, version in sorted({tuple(line.split()[:2]) for line in tree.splitlines()}):
    package = packages[crate, version]
    if package["source"] is None:
        continue
    home = Path(package["manifest_path"]).parent
    files = [f for f in sorted(home.rglob("*"))
             if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE"))]
    if any(f.name == "LICENSE-MIT" for f in files):
        files = [f for f in files if f.name not in ("LICENSE-APACHE", "COPYING")]
    if crate == "staix-cli-output":
        files.append(home.parent / "LICENSE")  # one license for all its languages
    if not files:
        sys.exit(f"Missing notice for {crate} {version}")
    for path in files:
        notices.setdefault(path.read_text(encoding="utf-8"), []).append(f"{crate} {version}")

print("\najob contains the following software under these notices.")
for text, names in notices.items():
    print(f"\n{'-' * 80}\n{', '.join(names)}\n\n{text}")
