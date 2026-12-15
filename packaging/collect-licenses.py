#!/usr/bin/env python3
"""Copy license and notice files from the locked Rust dependency sources."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tomllib


NOTICE = re.compile(r"^(?:licen[cs]e|copying|copyright|notice|unlicense)(?:$|[_. -])", re.I)
TREE_PACKAGE = re.compile(r"^(\S+) v(\S+)")
NORMALIZE = {
    "Apache-2.0/MIT": "Apache-2.0 OR MIT",
    "MIT/Apache-2.0": "MIT OR Apache-2.0",
    "Unlicense/MIT": "Unlicense OR MIT",
}


def run(root, command):
    return subprocess.run(command, cwd=root, text=True, check=True, stdout=subprocess.PIPE).stdout


def host_target(root):
    for line in run(root, ["rustc", "-vV"]).splitlines():
        if line.startswith("host: "):
            return line[6:]
    raise ValueError("rustc did not declare its host target")


def package_key(package):
    return package["name"], package["version"]


def select(root, index, features, target, all_locked):
    registry = [p for p in index["packages"] if p["source"] is not None]
    if all_locked:
        return sorted(registry, key=package_key)
    tree = [
        "cargo", "tree", "--offline", "--locked", "-p", "ddb-app",
        "--target", target or host_target(root),
        "--edges", "no-build,no-dev,no-proc-macro", "--prefix", "none",
    ]
    if features:
        tree += ["--features", ",".join(features)]
    keys = {
        match.groups() for line in run(root, tree).splitlines()
        if (match := TREE_PACKAGE.match(line))
    }
    selected = sorted((p for p in registry if package_key(p) in keys), key=package_key)
    if len({package_key(p) for p in selected}) != len(selected):
        raise ValueError("ambiguous Cargo packages from multiple sources")
    return selected


def safe_file(base, relative):
    if relative.is_absolute() or ".." in relative.parts:
        raise ValueError(f"license file must be a relative path: {relative}")
    path = (base / relative).resolve(strict=True)
    if not path.is_file() or not path.is_relative_to(base):
        raise ValueError(f"license file outside source directory: {relative}")
    return path


def original_files(base, package):
    candidates = set()
    for path in base.rglob("*"):
        if not path.is_file():
            continue
        relative = path.relative_to(base)
        if (
            any(part.lower() == "licenses" for part in relative.parts[:-1])
            or NOTICE.match(path.name)
        ) and path.suffix.lower() not in {".rs", ".c", ".h"}:
            candidates.add(relative)
    if package["license_file"]:
        # Cargo license-file is relative to the package manifest.
        candidates.add(Path(package["license_file"]))
    return {relative: safe_file(base, relative) for relative in candidates}


def supplemental(base, supplied, records, checksums, package):
    name, version = package_key(package)
    label = key = f"{name}-{version}"
    if name.startswith("symphonia-") and version == "0.5.5":
        key = "symphonia-0.5.5"
    if name in {"winapi-i686-pc-windows-gnu", "winapi-x86_64-pc-windows-gnu"} and version == "0.4.0":
        key = "winapi-import-libraries-0.4.0"
    if key not in records:
        return {}
    record = records[key]
    if "archive_sha256" in record:
        # Older import-library archives predate Cargo's revision stamp.
        # Their published payload was checked against this exact upstream tree.
        digest = checksums.get((name, version, package["source"]))
        if digest != record["archive_sha256"][label]:
            raise ValueError(f"{label} has a different Cargo archive checksum")
    else:
        vcs = json.loads((base / ".cargo_vcs_info.json").read_text(encoding="utf-8"))
        if vcs["git"]["sha1"] != record["revision"]:
            raise ValueError(f"{label} has a different upstream revision")
    result = {}
    for filename, info in record["files"].items():
        relative = Path(filename)
        path = safe_file(supplied / key, relative)
        if hashlib.sha256(path.read_bytes()).hexdigest() != info["sha256"]:
            raise ValueError(f"changed upstream notice: {key}/{filename}")
        result[relative] = path
    return result


def preserve(original, destination, seen):
    data = original.read_bytes()
    digest = hashlib.sha256(data).digest()
    previous = seen.get(digest)
    destination.parent.mkdir(parents=True, exist_ok=True)
    if previous is not None and previous.read_bytes() == data:
        destination.symlink_to(os.path.relpath(previous, destination.parent))
    else:
        destination.write_bytes(data)
        destination.chmod(0o644)
        seen[digest] = destination


def rust_notices(output, distribution, seen):
    if distribution == "fedora":
        library_notice = Path("/usr/share/doc/rust/COPYRIGHT-library.html")
        library_dir = Path("/usr/share/doc/rust/licenses")
        docs = [
            Path("/usr/share/licenses/rust") / name
            for name in ("COPYRIGHT", "LICENSE-MIT", "LICENSE-APACHE")
        ]
        docs.append(Path("/usr/share/licenses/rust-std-static/cargo-vendor.txt"))
    else:
        library_notice = Path("/usr/share/licenses/rust/COPYRIGHT-library.html.rustc")
        library_dir = Path("/usr/share/doc/rustc/licenses")
        docs = []
    if not library_notice.is_file():
        raise ValueError(f"Rust standard-library notice is missing: {library_notice}")
    root = output / "rust-std"
    preserve(library_notice, root / "COPYRIGHT-library.html", seen)
    for notice in docs:
        if notice.is_file():
            preserve(notice, root / notice.name, seen)
    # Toolchain documentation covers components beyond the standard library.
    # Preserve its local references, not every generic compiler license.
    linked = set(re.findall(r'href="licenses/([^"#]+)"', library_notice.read_text(encoding="utf-8")))
    for reference in sorted(linked):
        relative = Path(reference)
        preserve(safe_file(library_dir, relative), root / "licenses" / relative, seen)


def collect(root, packages, output, all_locked, project_notices, rust_distribution):
    supplied = root / "packaging/licenses"
    records = json.loads((supplied / "upstream.json").read_text(encoding="utf-8"))
    lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
    checksums = {
        (*package_key(p), p.get("source")): p["checksum"]
        for p in lock["package"] if "checksum" in p
    }
    plans = []
    missing = []
    for package in packages:
        label = "-".join(package_key(package))
        base = Path(package["manifest_path"]).parent.resolve(strict=True)
        files = original_files(base, package)
        provenance = "Cargo package"
        if not files:
            files = supplemental(base, supplied, records, checksums, package)
            provenance = "Pinned upstream release"
        if not files:
            missing.append(label)
            provenance = "No verified notice file"
        declared = package["license"]
        if not declared and not package["license_file"]:
            raise ValueError(f"{label} does not declare license metadata")
        terms = NORMALIZE.get(declared, declared) or f"license-file: {package['license_file']}"
        plans.append((label, terms, files, provenance))

    for label in missing:
        print(f"no verified notice file for {label}", file=sys.stderr)
    if missing and not all_locked:
        raise ValueError("the runtime notice bundle is incomplete")

    output.mkdir(parents=True, exist_ok=False)
    seen = {}
    if project_notices:
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            file = output.parent / name
            seen[hashlib.sha256(file.read_bytes()).digest()] = file
    rows = ["Package\tDeclared license terms\tNotice source"]
    for label, terms, files, provenance in plans:
        for relative, original in sorted(files.items()):
            preserve(original, output / label / relative, seen)
        rows.append(f"{label}\t{terms}\t{provenance}")
    if rust_distribution:
        rust_notices(output, rust_distribution, seen)
    shutil.copyfile(supplied / "upstream.json", output / "upstream.json")
    (output / "packages.tsv").write_text("\n".join(rows) + "\n", encoding="utf-8")
    print(f"recorded {len(plans)} packages; copied notices for {len(plans) - len(missing)}")
    if missing:
        print("the all-target source inventory is not complete", file=sys.stderr)
    return 1 if missing else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory for notice files")
    parser.add_argument("--feature", action="append", default=[], help="extra ddb-app feature")
    parser.add_argument("--target", help="Cargo target tuple; defaults to the compiler host")
    parser.add_argument("--all-locked", action="store_true", help="inventory all vendored sources")
    parser.add_argument("--rust-notices", choices=["fedora", "arch"],
                        help="copy standard-library notices from the distribution Rust toolchain")
    parser.add_argument("--project-notices", action="store_true",
                        help="reuse the project license files installed beside this directory")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    try:
        index = json.loads(run(root, ["cargo", "metadata", "--format-version", "1",
                                      "--offline", "--locked", "--all-features"]))
        return collect(root, select(root, index, args.feature, args.target, args.all_locked),
                       args.output, args.all_locked, args.project_notices, args.rust_notices)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
