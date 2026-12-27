#!/usr/bin/env python3
"""Collects the licences of all that is in a release.

    licences.py DIRECTORY ARGUMENTS...

The arguments are those of `cargo tree` that say what is built: packages and
targets. Each file is named after what it is for and its licence; NOTICE.txt
says where parts come from that are no crates.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FILE = re.compile(r"(un)?licen[cs]e([-.].+)?|copying|copyright.*", re.IGNORECASE)


def cargo(*arguments):
    command = ["cargo", *arguments]
    return subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, encoding="utf-8", check=True).stdout


def main(directory, *built):
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)

    def write(name, *files):
        texts = [file.read_text(encoding="utf-8", errors="replace").strip("\n") for file in files]
        (directory / f"{name}.txt").write_text("\n\n\n".join(texts), encoding="utf-8")

    # These say more than the crates' own, if those have any.
    ours = {}
    for file in (ROOT / "crates/crabplay-core/LICENSES").iterdir():
        licence, name = re.fullmatch(r"(BSD-\d-Clause|[A-Z]+)-(.+)", file.stem).groups()
        ours[name] = licence, file

    # Only `tree` knows what is linked, and only `metadata` where it is.
    tree = cargo("tree", *built, "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}")
    linked = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    crates = json.loads(cargo("metadata", "--format-version", "1"))["packages"]
    unused = {crate["name"] for crate in crates} - {name for name, _ in linked}
    for crate in crates:
        name = crate["name"]
        # Those of this repository have no source.
        if crate["source"] is None or name in ours or (name, f"v{crate['version']}") not in linked:
            continue
        licence = crate["license"].replace("/", " OR ")
        files = sorted(f for f in Path(crate["manifest_path"]).parent.rglob("*") if FILE.fullmatch(f.name) and f.is_file())
        mit = [f for f in files if "MIT" in licence and "MIT" in f.name.upper()]
        if mit:
            write(f"{name}, MIT", mit[0])
        elif files:
            write(f"{name}, {licence}", *files)
        else:
            sys.exit(f"{name} has no licence file")

    for name, (licence, file) in ours.items():
        if name not in unused:
            write(f"{name}, {licence}", file)
    write("CrabPlay, Apache-2.0", ROOT / "LICENSE")
    fairplay = ROOT / "crates/crabplay-fairplay"
    write("crabplay-fairplay, LGPL-3.0 (with GPL-3.0)", fairplay / "LICENSE-LGPL-3.0", fairplay / "LICENSE-GPL-3.0")
    write("NOTICE", ROOT / "NOTICE")


main(*sys.argv[1:])
