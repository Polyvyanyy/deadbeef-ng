#!/usr/bin/env python3
"""Check every locked package against the shared Cargo toolchain baseline."""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tomllib


def version(value):
    parts = value.split(".")
    if len(parts) not in (2, 3) or any(not p.isdecimal() for p in parts):
        raise ValueError(f"invalid Rust version: {value}")
    return tuple(int(p) for p in (parts + ["0"] * (3 - len(parts))))


def key(package):
    return (package["name"], package["version"], package.get("source") or "")


def inspect(root, offline):
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    workspace = manifest["workspace"]["package"]
    baseline_text = workspace["rust-version"]
    baseline = version(baseline_text)
    if workspace["edition"] != "2021" or not version("1.82") <= baseline <= version("1.84"):
        raise ValueError("workspace must use edition 2021 and Rust 1.82–1.84")
    lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
    cargo = ["cargo", "metadata", "--locked", "--all-features", "--format-version", "1"]
    if offline:
        cargo.append("--offline")
    result = subprocess.run(cargo, cwd=root, check=True, capture_output=True, text=True)
    metadata = json.loads(result.stdout)
    packages = {key(package): package for package in metadata["packages"]}
    members = set(metadata["workspace_members"])
    locked = {key(package) for package in lock["package"]}
    missing = locked - packages.keys()
    errors = []
    for item in sorted(missing):
        errors.append(f"no metadata for locked package {item[0]} {item[1]} {item[2]}")
    undeclared = []
    for item in sorted(locked & packages.keys()):
        package = packages[item]
        label = f"{item[0]} {item[1]}"
        edition = package["edition"]
        declared = package.get("rust_version")
        if edition not in {"2015", "2018", "2021"}:
            errors.append(f"{label}: edition {edition} is newer than 2021")
        if package["id"] in members and (edition != "2021" or declared != baseline_text):
            errors.append(f"{label}: workspace member does not inherit edition and MSRV")
        if declared is None:
            undeclared.append(label)
        elif version(declared) > baseline:
            errors.append(f"{label}: needs Rust {declared}, workspace is {baseline_text}")
    if errors:
        for error in errors:
            print(f"error: {error}", file=sys.stderr)
        return 1
    print(f"checked {len(locked)} locked packages for Rust {baseline_text}")
    if undeclared:
        print("no declared MSRV (requires compiler verification): " + ", ".join(undeclared))
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline", action="store_true", help="resolve using the local Cargo cache")
    args = parser.parse_args()
    try:
        return inspect(Path(__file__).resolve().parents[1], args.offline)
    except subprocess.CalledProcessError as error:
        print(error.stderr or str(error), file=sys.stderr, end="")
    except (KeyError, OSError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
