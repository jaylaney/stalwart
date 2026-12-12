#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Jay Laney
# SPDX-License-Identifier: AGPL-3.0-only
"""Verify the shipping binary's fork identity and write its release provenance (Python 3.11+)."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import tomllib


TARGET = "x86_64-unknown-linux-gnu"
CPU_BASELINE = "x86-64-v2"
COMMIT = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})\Z")
# Upstream release tags the verifier can resolve without a local tag (final review D7).
# Upstream's tags are lightweight, and a release checkout fetches none of them. Pin the
# new tag here when merging an upstream release, as `git ls-remote` against upstream reports it.
PINNED_UPSTREAM_TAGS = {
    "v0.16.27": "aa47d8ef7bfba7200d3293198ac2592747b20e73",
    "v1.0.1": "23b69755cb3cd8ecd952fe0443c5ac067a506184",
    "v1.0.2": "1d66d65daf4828d7a6b38214873cab02274fd55b",
    "v1.0.3": "8b32686532d34623e9ce8e1237cf2bed9554af38",
    "v1.1.1": "3adead91f3c87e7415b58c9ed8e6ec05a5dda521",
    "v1.2.3": "a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e",
}


def load_metadata(root):
    with (root / "fork-release.toml").open("rb") as source:
        metadata = tomllib.load(source)
    for key in ("version", "upstream_tag", "upstream_commit"):
        if not isinstance(metadata.get(key), str) or not metadata[key]:
            raise ValueError(f"fork-release.toml requires nonempty {key}")
    if not COMMIT.fullmatch(metadata["upstream_commit"]):
        raise ValueError("upstream_commit must be a full lowercase hexadecimal commit")
    with (root / "crates/main/Cargo.toml").open("rb") as source:
        manifest = tomllib.load(source)
    if manifest.get("package", {}).get("version") != metadata["version"]:
        raise ValueError("shipping package version does not match fork-release.toml")
    return metadata


def verify_upstream_version(root, metadata):
    """The pinned upstream tag's version equals the internal crates' package version.

    The internal crates keep upstream's version (`crates/common/Cargo.toml`), and every
    upstream merge brings the new one. So a pin left unchanged after a merge (for example
    `v0.16.27` on a 1.0.1 base) is refused even when no later upstream tag is known
    (`PINNED_UPSTREAM_TAGS` not extended, no local upstream tags): the Task 9 review's M1.
    """
    with (root / "crates/common/Cargo.toml").open("rb") as source:
        crate_version = tomllib.load(source).get("package", {}).get("version")
    tag = metadata["upstream_tag"]
    if not isinstance(crate_version, str) or not crate_version:
        raise ValueError("crates/common/Cargo.toml has no package version")
    if tag.removeprefix("v") != crate_version:
        raise ValueError(
            f"upstream_tag {tag} does not match the internal crates' version {crate_version} "
            "(crates/common/Cargo.toml); fork-release.toml's upstream pin is stale"
        )


def validate_identity(metadata, version_output, help_output, source_commit, ref):
    if not COMMIT.fullmatch(source_commit):
        raise ValueError("source commit must be a full lowercase hexadecimal commit")
    expected = (
        f"Stalwart Server fork v{metadata['version']} "
        f"(upstream {metadata['upstream_tag']} {metadata['upstream_commit']}; "
        f"source {source_commit}; clean)"
    )
    if version_output.strip() != expected:
        raise ValueError(f"binary --version does not match clean release identity: {expected}")
    if not help_output.splitlines() or help_output.splitlines()[0] != expected:
        raise ValueError("binary --help must start with the same release identity")
    if ref.startswith("fork-v"):
        ref = "refs/tags/" + ref
    if ref.startswith("refs/tags/") and ref != f"refs/tags/fork-v{metadata['version']}":
        raise ValueError("release tag does not match fork-release.toml version")


def command_output(command, **kwargs):
    return subprocess.check_output(command, text=True, timeout=30, **kwargs).strip()


def verify_checkout(root, source_commit):
    prefix = ["git", "-C", str(root)]
    actual_root = Path(command_output(prefix + ["rev-parse", "--show-toplevel"])).resolve()
    if actual_root != root:
        raise ValueError("release root must be its own Git checkout")
    if command_output(prefix + ["rev-parse", "HEAD"]) != source_commit:
        raise ValueError("requested source commit does not match checked-out HEAD")
    if command_output(prefix + ["status", "--porcelain", "--untracked-files=no"]):
        raise ValueError("release checkout has tracked modifications")


def git_status(root, *args):
    return subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, timeout=30
    )


def is_ancestor(root, ancestor, descendant):
    result = git_status(root, "merge-base", "--is-ancestor", ancestor, descendant)
    if result.returncode not in (0, 1):
        raise ValueError(
            f"cannot check whether {ancestor} is an ancestor of {descendant} "
            "(a shallow checkout? fetch the full history)"
        )
    return result.returncode == 0


def local_upstream_tags(root):
    """Local `v*` tags, the names upstream's releases use, as {tag: commit}."""
    listing = git_status(
        root, "for-each-ref", "--format=%(refname:strip=2) %(objectname) %(*objectname)",
        "refs/tags/v*",
    )
    if listing.returncode != 0:
        raise ValueError("cannot list the checkout's tags")
    tags = {}
    for line in listing.stdout.splitlines():
        name, *objects = line.split()
        tags[name] = objects[-1]
    return tags


def verify_upstream(root, metadata, source_commit):
    """Final review D7: the pinned upstream commit is the one the tag names, it is in the
    source's history, and no later known upstream release is."""
    tag, commit = metadata["upstream_tag"], metadata["upstream_commit"]
    local = local_upstream_tags(root)
    names = {source: known[tag] for source, known in
             (("local tag", local), ("pinned tag", PINNED_UPSTREAM_TAGS)) if tag in known}
    if not names:
        raise ValueError(
            f"upstream tag {tag} is neither a local tag nor in PINNED_UPSTREAM_TAGS; fetch it "
            "by URL or pin it"
        )
    for source, named in names.items():
        if named != commit:
            raise ValueError(f"upstream_tag {tag} ({source}) names {named}, not upstream_commit "
                             f"{commit}")
    if not is_ancestor(root, commit, source_commit):
        raise ValueError(f"upstream_commit {commit} is not an ancestor of the source")
    for later, named in sorted({**PINNED_UPSTREAM_TAGS, **local}.items()):
        if (named != commit and git_status(root, "cat-file", "-e", f"{named}^{{commit}}")
                .returncode == 0 and is_ancestor(root, named, source_commit)
                and is_ancestor(root, commit, named)):
            raise ValueError(f"upstream {later} ({named}) is merged after the pinned {tag}; "
                             "fork-release.toml is stale")


def minimum_glibc(binary, root):
    with (root / ".cargo/config.toml").open("rb") as source:
        config = tomllib.load(source)
    flags = config["target"]["cfg(all(target_arch = \"x86_64\", not(target_env = \"musl\")))"][
        "rustflags"
    ]
    if ["-C", f"target-cpu={CPU_BASELINE}"] != flags:
        raise ValueError("CPU baseline changed; update release compatibility metadata")
    versions = re.findall(
        r"\bGLIBC_(\d+(?:\.\d+)+)\b",
        command_output(["readelf", "--version-info", str(binary)]),
    )
    if not versions:
        raise ValueError("shipping GNU/Linux binary has no inspectable GLIBC requirement")
    return max(versions, key=lambda value: tuple(map(int, value.split("."))))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--source-commit", required=True)
    parser.add_argument("--ref", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--inspect-elf", action="store_true")
    args = parser.parse_args()
    root = args.root.resolve()
    binary = args.binary.resolve()
    try:
        metadata = load_metadata(root)
        verify_checkout(root, args.source_commit)
        verify_upstream_version(root, metadata)
        verify_upstream(root, metadata, args.source_commit)
        binary_environment = os.environ.copy()
        binary_environment.pop("CONFIG_PATH", None)
        version = command_output([str(binary), "--version"], env=binary_environment)
        help_text = command_output(
            [str(binary), "--help"], env=binary_environment, stderr=subprocess.STDOUT
        )
        validate_identity(metadata, version, help_text, args.source_commit, args.ref)
        glibc = minimum_glibc(binary, root) if args.inspect_elf else None
        libc_name, libc_version = platform.libc_ver()
        provenance = {
            "fork_version": metadata["version"],
            "release_tag": f"fork-v{metadata['version']}",
            "upstream_tag": metadata["upstream_tag"],
            "upstream_commit": metadata["upstream_commit"],
            "source_commit": args.source_commit,
            "source_state": "clean",
            "build_identity": version,
            "target": TARGET,
            "cpu_baseline": CPU_BASELINE,
            "default_features": False,
            "features": ["rocks"],
            "build_host": platform.platform(),
            "build_host_libc": {"name": libc_name, "version": libc_version},
            "minimum_glibc_symbol_version": glibc,
            "binary": binary.name,
            "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        }
        args.output.write_text(json.dumps(provenance, indent=2) + "\n")
        print(version)
        if glibc:
            print(f"Required GLIBC symbol version: {glibc}; CPU baseline: {CPU_BASELINE}")
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Product release verification failed: {error}\n")


if __name__ == "__main__":
    main()
