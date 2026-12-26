#!/usr/bin/env python3
"""Check one archive before extraction or the entire release against smoke evidence."""

import argparse
import hashlib
from pathlib import Path
import subprocess
import tarfile

ROOT = Path(__file__).resolve().parent.parent
MAC = ("aarch64-apple-darwin", "x86_64-apple-darwin")
TARGETS = (*MAC, "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu")


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def exact_files(directory, names):
    require({p.name for p in directory.iterdir()} == names, f"Unexpected file set in {directory}")
    for path in directory.iterdir():
        require(path.is_file() and not path.is_symlink(), f"Expected regular file {path.name}")


def check(directory, stem):
    archive = directory / f"{stem}.tar.gz"
    checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
    require((directory / f"{stem}.sha256").read_bytes() ==
            f"{checksum}  {archive.name}\n".encode(), f"Bad checksum for {stem}")
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        require(sorted(m.name for m in members) == ["LICENSE", "ajob", "console/plugin.ts"],
                f"Unexpected members in {stem}")
        for m in members:
            require(m.isfile() and m.size > 0 and m.uid == m.gid == 0 and
                    m.uname in ("", "root") and m.gname in ("", "root") and not m.pax_headers and
                    m.mode == (0o755 if m.name == "ajob" else 0o644), f"Invalid {m.name} in {stem}")
        license_text = tar.extractfile("LICENSE").read()
        require(license_text.startswith((ROOT / "LICENSE").read_bytes()) and
                b"Rust standard library " in license_text and b"plist v" in license_text,
                f"Missing notices in {stem}")
        require(tar.extractfile("console/plugin.ts").read() == (ROOT / "console/plugin.ts").read_bytes(),
                f"Altered console plugin in {stem}")
    return checksum


parser = argparse.ArgumentParser()
parser.add_argument("tag")
parser.add_argument("directory", type=Path)
mode = parser.add_mutually_exclusive_group(required=True)
mode.add_argument("--target", choices=TARGETS)
mode.add_argument("--evidence", type=Path)
mode.add_argument("--draft", type=Path)
args = parser.parse_args()
subprocess.run([ROOT / "scripts/check-versions.sh", args.tag], check=True, stdout=subprocess.DEVNULL)
targets = (args.target,) if args.target else TARGETS
stems = {t: f"ajob-{args.tag}-{t}" for t in targets}
names = {stem + ext for stem in stems.values() for ext in (".tar.gz", ".sha256")}
exact_files(args.directory, names)
hashes = {target: check(args.directory, stem) for target, stem in stems.items()}
if args.target:
    print(hashes[args.target])
elif args.draft:
    exact_files(args.draft, names)
    for name in names:
        require((args.directory / name).read_bytes() == (args.draft / name).read_bytes(),
                f"Draft differs for {name}")
else:
    # Each smoke job records its tested digest and verified signature status.
    exact_files(args.evidence, set(TARGETS))
    signed = True
    for target, digest in hashes.items():
        proof = (args.evidence / target).read_text()
        require(proof in (f"{digest} signed=true\n", f"{digest} signed=false\n"),
                f"Invalid smoke evidence for {target}")
        if target in MAC:
            signed &= proof.endswith("signed=true\n")
    print("macos_signed=" + str(signed).lower())
    print("publish=" + str(signed and "-" not in args.tag).lower())
