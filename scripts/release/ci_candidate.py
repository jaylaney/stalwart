#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Jay Laney
# SPDX-License-Identifier: AGPL-3.0-only
"""The CI candidate's identity: its inputs, its producer outputs and every consumer's check.

Standard library only (Python 3.11+). Subcommands, in the order `test.yml` uses them:

- `inputs`: the manual dispatch's candidate inputs (none on push, pull request or schedule),
  checked by the `style` job's first step, which every other job of `test.yml` needs. An
  expected candidate SHA alone keeps the build; with the release workflow run id, artifact id
  and expected raw SHA-256 it selects a `product-build.yml` artifact. A partial group, a
  malformed value, a value with surrounding whitespace or a SHA other than the run's own commit
  is refused before any other job starts.
- `release-run`: read-only API checks that the artifact belongs to a successful run of the
  fork's `product-build.yml` whose head is the expected commit.
- `release-files`: the downloaded artifact's two inner checksums, its raw digest against the
  input, its provenance and the attestation of the binary and of the provenance against that
  workflow and commit; installs the verified executable.
- `identity`: the producer's outputs `source-commit` and `binary-sha256`, from the verifier's
  provenance and a fresh hash of the binary, and `producing-run`: `build:<run>/<attempt>` of
  this workflow run, or `release:<run>` of the selected `product-build.yml` run.
- `consumer`: a consumer job's check of the extracted executable against those outputs, the
  checkout and the workflow's commit, hashed before it is ever run.
- `writer`: the published `0.4.0-beta.1` writer: archive, `SHA256SUMS`, inner checksums, raw
  digest, provenance and both attestations against the fork's product workflow, the tag and
  the writer commit; installs the verified executable.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile

REPO = "jaylaney/stalwart"
PRODUCT_WORKFLOW = ".github/workflows/product-build.yml"
SIGNER_WORKFLOW = f"{REPO}/{PRODUCT_WORKFLOW}"
ARTIFACT_PREFIX = "stalwart-x86_64-unknown-linux-gnu-"
RELEASE_FILES = ("stalwart", "stalwart.provenance.json", "stalwart.sha256")

# The published writer, `release-0.4.0-beta-1` (2026-11-22). Its notes list these values.
WRITER_TAG = "fork-v0.4.0-beta.1"
WRITER_COMMIT = "adb417777a40658ef54acaf06b527dce8c6f8682"
WRITER_ARCHIVE = "stalwart-0.4.0-beta.1-x86_64-unknown-linux-gnu.tar.gz"
WRITER_ARCHIVE_SHA256 = "ef9b4c81df9905f64c0ab5ae282b25cf1f52e179b276b0a0ae28f5825de5c7ef"
WRITER_BINARY_SHA256 = "f32b7c5c0c799ba77f78eba3583119743410f31ba502b1688b83ac913d3a3d10"
WRITER_ASSETS = ("SHA256SUMS", WRITER_ARCHIVE, "stalwart.provenance.json")
WRITER_MEMBERS = ("stalwart", "stalwart.provenance.json", "stalwart.sha256",
                  "stalwart.sigstore.jsonl")

SHA1 = re.compile(r"[0-9a-f]{40}\Z")
SHA256 = re.compile(r"[0-9a-f]{64}\Z")
NUMBER = re.compile(r"[1-9][0-9]{0,19}\Z")
CHECKSUM_LINE = re.compile(r"([0-9a-f]{64}) [ *]([^/\s]+)\Z")
INPUTS = ("CANDIDATE_SHA", "RELEASE_RUN_ID", "RELEASE_ARTIFACT_ID", "RELEASE_SHA256")


class Refused(Exception):
    pass


def expect(condition, message):
    if not condition:
        raise Refused(message)


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as source:
        for block in iter(lambda: source.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def run(command, env=None):
    """A command's standard output; a nonzero exit is a refusal."""
    result = subprocess.run(command, capture_output=True, text=True, env=env, timeout=600)
    expect(result.returncode == 0,
           f"{command[0]} {command[1] if len(command) > 1 else ''} failed "
           f"(status {result.returncode}): {result.stderr.strip()[-400:]}")
    return result.stdout


def write_outputs(values):
    """Step outputs, to $GITHUB_OUTPUT when set (and always to standard output)."""
    for key, value in values.items():
        print(f"{key}={value}")
    path = os.environ.get("GITHUB_OUTPUT")
    if path:
        with open(path, "a") as output:
            for key, value in values.items():
                output.write(f"{key}={value}\n")


def head_commit(root):
    return run(["git", "-C", str(root), "rev-parse", "HEAD"]).strip()


def regular_file(path, name):
    info = os.lstat(path)
    expect(stat.S_ISREG(info.st_mode), f"{name} is not a regular file")
    expect(info.st_nlink == 1, f"{name} has another link")
    return info


# inputs


def check_inputs(env, event, workflow_sha, head):
    """The candidate mode, or a refusal; every value is checked before any other job starts."""
    values = {name: env.get(f"INPUT_{name}", "") for name in INPUTS}
    for name, value in values.items():
        expect(value == value.strip(), f"the candidate input {name.lower()} has leading or "
               "trailing whitespace")
    group = [values[name] for name in INPUTS[1:]]
    if event != "workflow_dispatch":
        expect(not any(values.values()), f"candidate inputs are only accepted on manual "
               f"dispatch, not on {event or 'an unknown event'}")
        return {"mode": "build"}
    expect(SHA1.match(workflow_sha or "") and workflow_sha == head,
           "the checkout is not the workflow's commit")
    if values["CANDIDATE_SHA"]:
        expect(SHA1.match(values["CANDIDATE_SHA"]),
               "the expected candidate SHA must be a full lowercase commit")
        expect(values["CANDIDATE_SHA"] == workflow_sha,
               "the expected candidate SHA is not the commit this run checked out")
    if not any(group):
        return {"mode": "build"}
    expect(all(group), "the release artifact needs its run id, artifact id and expected "
           "SHA-256 together")
    expect(values["CANDIDATE_SHA"], "a release artifact needs the expected candidate SHA")
    expect(NUMBER.match(values["RELEASE_RUN_ID"]), "the release run id must be a number")
    expect(NUMBER.match(values["RELEASE_ARTIFACT_ID"]),
           "the release artifact id must be a number")
    expect(SHA256.match(values["RELEASE_SHA256"]),
           "the expected SHA-256 must be 64 lowercase hexadecimal digits")
    return {"mode": "release", "run-id": values["RELEASE_RUN_ID"],
            "artifact-id": values["RELEASE_ARTIFACT_ID"],
            "artifact-name": ARTIFACT_PREFIX + values["CANDIDATE_SHA"]}


# release-run


def check_release_run(api, run_id, artifact_id, commit):
    """Membership of the artifact in a successful product-build run at the commit."""
    workflow_run = api(f"repos/{REPO}/actions/runs/{run_id}")
    expect(str(workflow_run.get("id")) == run_id, "the API answered another run")
    expect(workflow_run.get("path") == PRODUCT_WORKFLOW,
           f"run {run_id} is not a run of {PRODUCT_WORKFLOW}")
    expect((workflow_run.get("repository") or {}).get("full_name") == REPO
           and (workflow_run.get("head_repository") or {}).get("full_name") == REPO,
           f"run {run_id} is not a run of {REPO}")
    expect(workflow_run.get("status") == "completed"
           and workflow_run.get("conclusion") == "success",
           f"run {run_id} did not complete successfully")
    expect(workflow_run.get("head_sha") == commit,
           f"run {run_id}'s head is not the expected commit")
    artifact = api(f"repos/{REPO}/actions/artifacts/{artifact_id}")
    expect(str(artifact.get("id")) == artifact_id, "the API answered another artifact")
    expect(artifact.get("name") == ARTIFACT_PREFIX + commit,
           f"artifact {artifact_id} is not the build of the expected commit")
    expect(not artifact.get("expired"), f"artifact {artifact_id} has expired")
    origin = artifact.get("workflow_run") or {}
    expect(str(origin.get("id")) == run_id and origin.get("head_sha") == commit,
           f"artifact {artifact_id} does not belong to run {run_id}")
    return {"artifact-name": artifact["name"]}


def gh_api(path):
    return json.loads(run(["gh", "api", "-H", "Accept: application/vnd.github+json", path]))


# release-files


def check_checksums(directory, listing, names):
    """Every line of a checksum file is one of the names, each named once, each matching."""
    seen = {}
    for line in listing.splitlines():
        match = CHECKSUM_LINE.match(line)
        expect(match is not None, "a checksum line is malformed")
        digest, name = match.groups()
        expect(name in names and name not in seen, f"unexpected checksum entry {name}")
        seen[name] = digest
    expect(sorted(seen) == sorted(names), "a checksum is missing")
    for name, digest in seen.items():
        expect(sha256_file(directory / name) == digest, f"{name} does not match its checksum")


def check_provenance(path, commit, digest):
    provenance = json.loads(Path(path).read_text())
    expect(provenance.get("source_commit") == commit,
           "the provenance names another source commit")
    expect(provenance.get("source_state") == "clean", "the provenance is not of a clean source")
    expect(provenance.get("binary_sha256") == digest,
           "the provenance names another binary digest")
    return provenance


def attestation_command(path, commit, source_ref=None, bundle=None):
    command = ["gh", "attestation", "verify", str(path), "--repo", REPO]
    if bundle is not None:
        command += ["--bundle", str(bundle)]
    command += ["--signer-workflow", SIGNER_WORKFLOW, "--source-digest", commit,
                "--signer-digest", commit]
    if source_ref is not None:
        command += ["--source-ref", source_ref]
    return command + ["--deny-self-hosted-runners"]


def install(source, output):
    output.parent.mkdir(parents=True, exist_ok=True)
    expect(not output.exists() and not output.is_symlink(), f"{output} already exists")
    shutil.copyfile(source, output)
    output.chmod(0o755)
    return output


def check_release_files(directory, commit, digest, output, verify=run):
    directory = Path(directory)
    entries = sorted(path.name for path in directory.iterdir())
    expect(entries == sorted(RELEASE_FILES), f"the artifact holds {entries}, "
           f"not exactly {list(RELEASE_FILES)}")
    for name in RELEASE_FILES:
        regular_file(directory / name, name)
    check_checksums(directory, (directory / "stalwart.sha256").read_text(),
                    ("stalwart", "stalwart.provenance.json"))
    expect(sha256_file(directory / "stalwart") == digest,
           "the artifact's binary is not the expected SHA-256")
    check_provenance(directory / "stalwart.provenance.json", commit, digest)
    for name in ("stalwart", "stalwart.provenance.json"):
        verify(attestation_command(directory / name, commit))
    installed = install(directory / "stalwart", Path(output))
    expect(sha256_file(installed) == digest, "the installed binary changed")
    return installed


# identity


def check_identity(binary, provenance, head, expected=None, env=None):
    env = os.environ if env is None else env
    release = env.get("RELEASE_RUN_ID", "")
    expect(bool(release) == bool(expected), "a release artifact needs both its run id and its "
           "expected SHA-256")
    if release:
        expect(NUMBER.match(release), "the release run id is malformed")
        producing = f"release:{release}"
    else:
        run_id, attempt = env.get("GITHUB_RUN_ID", ""), env.get("GITHUB_RUN_ATTEMPT", "")
        expect(NUMBER.match(run_id) and NUMBER.match(attempt),
               "this workflow run's id or attempt is missing or malformed")
        producing = f"build:{run_id}/{attempt}"
    regular_file(binary, "the product binary")
    record = json.loads(Path(provenance).read_text())
    digest = sha256_file(binary)
    expect(record.get("source_commit") == head, "the verifier's source is not the checkout")
    expect(record.get("binary_sha256") == digest,
           "the binary changed after the verifier hashed it")
    if expected:
        expect(digest == expected, "the product binary is not the selected artifact")
    return {"source-commit": head, "binary-sha256": digest, "producing-run": producing}


# consumer


def check_consumer(binary, source, digest, workflow_sha, head, version=None):
    """The extracted executable is the producer's: hashed and compared before it runs."""
    expect(SHA1.match(source or "") and SHA256.match(digest or ""),
           "the producer's identity outputs are missing or malformed")
    expect(source == workflow_sha, "the producer's source is not the workflow's commit")
    expect(source == head, "the producer's source is not this job's checkout")
    info = regular_file(binary, "the product binary")
    expect(info.st_mode & stat.S_IXUSR, "the product binary is not executable")
    expect(sha256_file(binary) == digest, "the product binary is not the producer's")
    text = (version or (lambda: run([str(binary), "--version"])))().strip()
    expect(text.endswith(f"; source {source}; clean)") and "\n" not in text,
           "the product binary's identity is not the producer's source")
    return text


# writer


def check_writer(download, extract, output, verify=run):
    download, extract = Path(download), Path(extract)
    entries = sorted(path.name for path in download.iterdir())
    expect(entries == sorted(WRITER_ASSETS), f"the release download holds {entries}")
    for name in WRITER_ASSETS:
        regular_file(download / name, name)
    expect(sha256_file(download / WRITER_ARCHIVE) == WRITER_ARCHIVE_SHA256,
           "the writer archive is not the published one")
    check_checksums(download, (download / "SHA256SUMS").read_text(), (WRITER_ARCHIVE,))
    extract.mkdir(parents=True, exist_ok=False)
    with tarfile.open(download / WRITER_ARCHIVE, "r:gz") as archive:
        members = archive.getmembers()
        expect(sorted(member.name for member in members) == sorted(WRITER_MEMBERS),
               "the writer archive holds other members")
        for member in members:
            expect(member.isreg(), f"{member.name} is not a regular file in the archive")
        archive.extractall(extract, filter="data")
    check_checksums(extract, (extract / "stalwart.sha256").read_text(),
                    ("stalwart", "stalwart.provenance.json"))
    expect(sha256_file(extract / "stalwart") == WRITER_BINARY_SHA256,
           "the writer binary is not the published one")
    expect((extract / "stalwart.provenance.json").read_bytes()
           == (download / "stalwart.provenance.json").read_bytes(),
           "the archive's provenance is not the published asset")
    check_provenance(extract / "stalwart.provenance.json", WRITER_COMMIT, WRITER_BINARY_SHA256)
    for name in ("stalwart", "stalwart.provenance.json"):
        verify(attestation_command(extract / name, WRITER_COMMIT,
                                   source_ref=f"refs/tags/{WRITER_TAG}",
                                   bundle=extract / "stalwart.sigstore.jsonl"))
    installed = install(extract / "stalwart", Path(output))
    expect(sha256_file(installed) == WRITER_BINARY_SHA256, "the installed writer changed")
    return installed


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("inputs")
    release_run = commands.add_parser("release-run")
    release_run.add_argument("--run-id", required=True)
    release_run.add_argument("--artifact-id", required=True)
    release_run.add_argument("--commit", required=True)
    release_files = commands.add_parser("release-files")
    release_files.add_argument("--directory", type=Path, required=True)
    release_files.add_argument("--commit", required=True)
    release_files.add_argument("--sha256", required=True)
    release_files.add_argument("--output", type=Path, required=True)
    identity = commands.add_parser("identity")
    identity.add_argument("--binary", type=Path, required=True)
    identity.add_argument("--provenance", type=Path, required=True)
    identity.add_argument("--expected-sha256", default="")
    consumer = commands.add_parser("consumer")
    consumer.add_argument("--binary", type=Path, required=True)
    writer = commands.add_parser("writer")
    writer.add_argument("--download", type=Path, required=True)
    writer.add_argument("--extract", type=Path, required=True)
    writer.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    root = Path.cwd()
    try:
        if args.command == "inputs":
            write_outputs(check_inputs(os.environ, os.environ.get("GITHUB_EVENT_NAME", ""),
                                       os.environ.get("GITHUB_SHA", ""), head_commit(root)))
        elif args.command == "release-run":
            expect(SHA1.match(args.commit), "the expected commit is malformed")
            write_outputs(check_release_run(gh_api, args.run_id, args.artifact_id,
                                            args.commit))
        elif args.command == "release-files":
            expect(SHA1.match(args.commit) and SHA256.match(args.sha256),
                   "the expected commit or SHA-256 is malformed")
            check_release_files(args.directory, args.commit, args.sha256, args.output)
            print(f"release artifact verified: {args.sha256}")
        elif args.command == "identity":
            write_outputs(check_identity(args.binary, args.provenance, head_commit(root),
                                         args.expected_sha256))
        elif args.command == "consumer":
            print(check_consumer(args.binary, os.environ.get("PRODUCT_SOURCE", ""),
                                 os.environ.get("PRODUCT_SHA256", ""),
                                 os.environ.get("GITHUB_SHA", ""), head_commit(root)))
        elif args.command == "writer":
            check_writer(args.download, args.extract, args.output)
            print(f"published writer verified: {WRITER_BINARY_SHA256}")
    except (Refused, OSError, ValueError, KeyError, tarfile.TarError,
            subprocess.SubprocessError) as error:
        print(f"ci_candidate {args.command}: refused: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
