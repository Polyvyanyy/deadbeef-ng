#!/usr/bin/env python3
"""Check coverage of the pinned upstream inventory and release dispositions."""

import argparse
from collections import Counter
import json
from pathlib import Path
import re
import sys


SECTIONS = {
    "Open issues": "issue",
    "Open and closed unmerged pull requests": "unmerged",
    "Merged reference pull requests": "merged",
    "Original plugin compatibility": "plugin",
    "Original core and shared code": "source",
    "Expanded workspace requirements": "workspace",
}
DISPOSITIONS = {"default-feature", "fix-by-design", "optional-module", "dropped-legacy"}
STATES = {"Candidate", "Planned", "Implemented", "Verified"}
COUNT = {"issue": 351, "unmerged": 157, "merged": 474}
WORKSPACE_IDS = (
    "PW-NATIVE", "PW-DOP", "DSD-PCM", "ALSA-DIRECT", "SIGNAL-PATH",
    "DSP-PEQ", "DSP-BS2B", "DSP-FIR", "ANALYTICS", "FLAC-MD5", "SMART-LISTS",
    "LEGACY-MIGRATION", "GUI-METER", "GUI-EXPANSIONS", "PROBE-AUDIO",
    "REMOTE-OFF", "REMOTE-API", "PREROLL-TRANSITION", "DEVICE-PROFILES",
    "SPECTROGRAM", "ABX-TESTER", "DITHER", "CHAPTERS", "BOOKMARK-RESUME",
    "SLEEP-INHIBIT", "GTK-1TO1",
)


def load_ids(root, collection):
    source = root / collection / "index.json"
    return json.loads(source.read_text(encoding="utf-8"))


def inventory(root):
    issues = load_ids(root, "issues")
    changes = load_ids(root, "prs")
    return {
        "issue": [item["number"] for item in issues],
        "unmerged": [item["number"] for item in changes if not item["merged_at"]],
        "merged": [item["number"] for item in changes if item["merged_at"]],
        "plugin": [
            path.name for path in (root / "deadbeef_old" / "plugins").iterdir() if path.is_dir()
        ],
        "workspace": WORKSPACE_IDS,
        "source": [
            f"{folder}/{path.name}"
            for folder in ("src", "shared")
            for path in (root / "deadbeef_old" / folder).iterdir()
        ],
    }


def read_rows(matrix):
    rows = {section: [] for section in SECTIONS.values()}
    names = {"ID", "Original plugin", "Source"}
    section = None
    for number, line in enumerate(matrix.read_text(encoding="utf-8").splitlines(), 1):
        if line.startswith("## "):
            section = SECTIONS.get(line[3:])
        if section is None or not (line.startswith("| ") and line.endswith(" |")):
            continue
        cells = [cell.strip() for cell in re.split(r"(?<!\\)\|", line[1:-1])]
        if cells[0] in names or set(cells[0]) <= {"-"}:
            continue
        rows[section].append((number, cells))
    return rows


def audit(root, matrix, repo, release):
    reference = inventory(root)
    rows = read_rows(matrix)
    members = {p.name for p in (repo / "crates").iterdir() if (p / "Cargo.toml").is_file()}
    members.update(("assets", "ddb-integration", "docs", "packaging"))
    errors = []
    unverified = []
    for section, expected in reference.items():
        seen = []
        for line, cells in rows[section]:
            try:
                if section in COUNT:
                    key, title, owner, disposition, check, status = cells
                    identifier = int(key.removeprefix("#"))
                elif section == "workspace":
                    identifier, title, owner, disposition, check, status = cells
                elif section == "plugin":
                    identifier, owner, disposition, check, status = cells
                    title = identifier
                else:
                    identifier, owner, check = cells
                    title, disposition, status = identifier, None, None
            except ValueError:
                errors.append(f"{matrix.name}:{line}: malformed {section} row")
                continue
            seen.append(identifier)
            historical = section == "merged"
            if not title or not check:
                errors.append(f"{matrix.name}:{line}: empty title or check")
            if owner not in members and not (historical and status == "Candidate" and owner == "unassigned"):
                errors.append(f"{matrix.name}:{line}: unknown owner {owner}")
            if status is not None and status not in STATES:
                errors.append(f"{matrix.name}:{line}: unknown state {status}")
            if disposition is not None and disposition not in DISPOSITIONS and not (
                historical and status == "Candidate" and disposition == "pending"
            ):
                errors.append(f"{matrix.name}:{line}: unknown disposition {disposition}")
            if not historical and status == "Candidate":
                errors.append(f"{matrix.name}:{line}: required item still needs triage")
            if (
                not historical
                and disposition in {"default-feature", "fix-by-design"}
                and status != "Verified"
            ):
                unverified.append(f"{section} {identifier}")
        missing = Counter(expected) - Counter(seen)
        extra = Counter(seen) - Counter(expected)
        if missing or extra or len(expected) != len(set(expected)):
            errors.append(f"{section}: missing {list(missing.elements())}; extra {list(extra.elements())}")
        if section in COUNT and len(expected) != COUNT[section]:
            errors.append(f"{section}: expected original snapshot count {COUNT[section]}, found {len(expected)}")
        print(f"{section}: mapped {len(seen)} of {len(expected)}")
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    print(f"mandatory verification pending: {len(unverified)}")
    if release and unverified:
        print("error: release checks are pending: " + ", ".join(unverified[:30]), file=sys.stderr)
    return int(bool(errors or (release and unverified)))


def main():
    repo = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input-root", type=Path, default=repo.parent)
    parser.add_argument("--release", action="store_true", help="require verification of all mandatory rows")
    args = parser.parse_args()
    try:
        return audit(args.input_root, repo / "docs" / "feature-matrix.md", repo, args.release)
    except (KeyError, OSError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
