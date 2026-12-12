# SPDX-FileCopyrightText: 2026 Jay Laney
# SPDX-License-Identifier: AGPL-3.0-only

import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import ci_candidate
from ci_candidate import Refused

SHA = "a" * 40
OTHER = "b" * 40
RUN, ARTIFACT = "123456", "987654"


def digest(data):
    return hashlib.sha256(data).hexdigest()


class InputTests(unittest.TestCase):
    def check(self, event="workflow_dispatch", sha=SHA, head=SHA, **values):
        env = {f"INPUT_{key.upper()}": value for key, value in values.items()}
        return ci_candidate.check_inputs(env, event, sha, head)

    def group(self, **changes):
        values = {"candidate_sha": SHA, "release_run_id": RUN, "release_artifact_id": ARTIFACT,
                  "release_sha256": "c" * 64}
        values.update(changes)
        return values

    def test_no_input_builds(self):
        for event in ("push", "pull_request", "schedule", "workflow_dispatch"):
            self.assertEqual(self.check(event=event)["mode"], "build")
        self.assertEqual(self.check(candidate_sha=SHA)["mode"], "build")

    def test_the_full_group_selects_the_artifact(self):
        mode = self.check(**self.group())
        self.assertEqual(mode, {"mode": "release", "run-id": RUN, "artifact-id": ARTIFACT,
                                "artifact-name": ci_candidate.ARTIFACT_PREFIX + SHA})

    def test_a_partial_group_is_refused(self):
        for missing in ("release_run_id", "release_artifact_id", "release_sha256",
                        "candidate_sha"):
            with self.subTest(missing=missing), self.assertRaises(Refused):
                self.check(**self.group(**{missing: ""}))
        with self.assertRaises(Refused):
            self.check(release_run_id=RUN)

    def test_malformed_values_are_refused(self):
        for change in ({"release_run_id": "12x"}, {"release_run_id": "0"},
                       {"release_artifact_id": "-1"}, {"release_sha256": "C" * 64},
                       {"release_sha256": "c" * 63}, {"candidate_sha": SHA[:12]},
                       {"candidate_sha": SHA.upper()}):
            with self.subTest(change=change), self.assertRaises(Refused):
                self.check(**self.group(**change))

    def test_another_commit_is_refused(self):
        with self.assertRaises(Refused):
            self.check(**self.group(candidate_sha=OTHER))
        with self.assertRaises(Refused):
            self.check(candidate_sha=OTHER)
        with self.assertRaises(Refused):
            self.check(head=OTHER, **self.group())

    def test_surrounding_whitespace_is_refused_at_the_first_check(self):
        # Review B7: the later steps receive the raw inputs, so a value that is only valid once
        # stripped is refused here instead of after a build or a download.
        for change in ({"release_sha256": "c" * 64 + " "}, {"candidate_sha": " " + SHA},
                       {"release_run_id": RUN + "\n"}, {"release_artifact_id": "\t" + ARTIFACT}):
            with self.subTest(change=change), self.assertRaises(Refused):
                self.check(**self.group(**change))
        for value in (" ", "\n"):
            with self.subTest(value=value), self.assertRaises(Refused):
                self.check(release_sha256=value)
            with self.subTest(value=value, event="push"), self.assertRaises(Refused):
                self.check(event="push", candidate_sha=value)

    def test_inputs_outside_manual_dispatch_are_refused(self):
        for event in ("push", "pull_request", "schedule"):
            with self.subTest(event=event), self.assertRaises(Refused):
                self.check(event=event, candidate_sha=SHA)


def workflow_run(**changes):
    value = {"id": int(RUN), "path": ci_candidate.PRODUCT_WORKFLOW,
             "repository": {"full_name": ci_candidate.REPO},
             "head_repository": {"full_name": ci_candidate.REPO},
             "status": "completed", "conclusion": "success", "head_sha": SHA}
    value.update(changes)
    return value


def artifact(**changes):
    value = {"id": int(ARTIFACT), "name": ci_candidate.ARTIFACT_PREFIX + SHA, "expired": False,
             "workflow_run": {"id": int(RUN), "head_sha": SHA}}
    value.update(changes)
    return value


class ReleaseRunTests(unittest.TestCase):
    def check(self, run_value=None, artifact_value=None):
        answers = {f"repos/{ci_candidate.REPO}/actions/runs/{RUN}": run_value or workflow_run(),
                   f"repos/{ci_candidate.REPO}/actions/artifacts/{ARTIFACT}":
                       artifact_value or artifact()}
        return ci_candidate.check_release_run(answers.__getitem__, RUN, ARTIFACT, SHA)

    def test_a_member_of_a_successful_product_run_passes(self):
        self.assertEqual(self.check()["artifact-name"], ci_candidate.ARTIFACT_PREFIX + SHA)

    def test_another_workflow_run_or_commit_is_refused(self):
        for change in ({"path": ".github/workflows/test.yml"}, {"conclusion": "failure"},
                       {"status": "in_progress"}, {"head_sha": OTHER},
                       {"repository": {"full_name": "someone/stalwart"}},
                       {"head_repository": {"full_name": "someone/stalwart"}},
                       {"id": 1}):
            with self.subTest(change=change), self.assertRaises(Refused):
                self.check(run_value=workflow_run(**change))

    def test_another_artifact_is_refused(self):
        for change in ({"name": "stalwart-product"},
                       {"name": ci_candidate.ARTIFACT_PREFIX + OTHER}, {"expired": True},
                       {"workflow_run": {"id": 1, "head_sha": SHA}},
                       {"workflow_run": {"id": int(RUN), "head_sha": OTHER}}, {"id": 2}):
            with self.subTest(change=change), self.assertRaises(Refused):
                self.check(artifact_value=artifact(**change))


class Files(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="ci-candidate-test-"))

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)


BINARY = b"\x7fELF candidate"


def provenance(commit=SHA, binary=BINARY):
    return json.dumps({"source_commit": commit, "source_state": "clean",
                       "binary_sha256": digest(binary)}).encode()


class ReleaseFileTests(Files):
    def artifact_dir(self, binary=BINARY, record=None, sums=None, extra=False):
        directory = self.root / "artifact"
        directory.mkdir()
        (directory / "stalwart").write_bytes(binary)
        record = provenance() if record is None else record
        (directory / "stalwart.provenance.json").write_bytes(record)
        if sums is None:
            sums = (f"{digest(binary)}  stalwart\n"
                    f"{digest(record)}  stalwart.provenance.json\n")
        (directory / "stalwart.sha256").write_text(sums)
        if extra:
            (directory / "notes.txt").write_text("x")
        return directory

    def check(self, directory, expected=digest(BINARY)):
        calls = []
        installed = ci_candidate.check_release_files(directory, SHA, expected,
                                                     self.root / "out" / "stalwart",
                                                     verify=calls.append)
        return installed, calls

    def test_a_verified_artifact_is_installed_after_both_attestations(self):
        installed, calls = self.check(self.artifact_dir())
        self.assertEqual(installed.read_bytes(), BINARY)
        self.assertTrue(os.access(installed, os.X_OK))
        self.assertEqual([call[3] for call in calls],
                         [str(self.root / "artifact" / "stalwart"),
                          str(self.root / "artifact" / "stalwart.provenance.json")])
        for call in calls:
            self.assertEqual(call[call.index("--signer-workflow") + 1],
                             ci_candidate.SIGNER_WORKFLOW)
            self.assertEqual(call[call.index("--source-digest") + 1], SHA)
            self.assertEqual(call[call.index("--signer-digest") + 1], SHA)
            self.assertIn("--deny-self-hosted-runners", call)

    def test_a_digest_mismatch_is_refused_before_attestation(self):
        directory = self.artifact_dir()
        with self.assertRaises(Refused):
            self.check(directory, expected="d" * 64)
        self.assertFalse((self.root / "out").exists())

    def test_bad_checksums_and_provenance_are_refused(self):
        cases = (
            {"sums": f"{digest(BINARY)}  stalwart\n"},
            {"sums": f"{'e' * 64}  stalwart\n{digest(provenance())}  stalwart.provenance.json\n"},
            {"sums": f"{digest(BINARY)}  ../stalwart\n"},
            {"record": provenance(commit=OTHER)},
            {"record": provenance(binary=b"other")},
            {"extra": True},
        )
        for case in cases:
            with self.subTest(case=case):
                directory = self.artifact_dir(**case)
                with self.assertRaises(Refused):
                    self.check(directory)
                shutil.rmtree(directory)

    def test_a_failed_attestation_is_refused(self):
        def fail(command):
            raise Refused("gh attestation failed")

        with self.assertRaises(Refused):
            ci_candidate.check_release_files(self.artifact_dir(), SHA, digest(BINARY),
                                             self.root / "out" / "stalwart", verify=fail)
        self.assertFalse((self.root / "out").exists())

    def test_a_symbolic_link_is_refused(self):
        directory = self.artifact_dir()
        (self.root / "real").write_bytes(BINARY)
        (directory / "stalwart").unlink()
        (directory / "stalwart").symlink_to(self.root / "real")
        with self.assertRaises(Refused):
            self.check(directory)


class IdentityTests(Files):
    def test_outputs_come_from_a_fresh_hash(self):
        binary = self.root / "stalwart"
        binary.write_bytes(BINARY)
        record = self.root / "provenance.json"
        record.write_bytes(provenance())
        build = {"GITHUB_RUN_ID": "4455", "GITHUB_RUN_ATTEMPT": "2"}
        self.assertEqual(ci_candidate.check_identity(binary, record, SHA, env=build),
                         {"source-commit": SHA, "binary-sha256": digest(BINARY),
                          "producing-run": "build:4455/2"})
        released = ci_candidate.check_identity(binary, record, SHA, digest(BINARY),
                                               env={**build, "RELEASE_RUN_ID": RUN})
        self.assertEqual(released["producing-run"], "release:" + RUN)
        for head, expected in ((OTHER, ""), (SHA, "f" * 64)):
            with self.subTest(head=head), self.assertRaises(Refused):
                ci_candidate.check_identity(binary, record, head, expected, env=build)
        binary.write_bytes(BINARY + b"!")
        with self.assertRaises(Refused):
            ci_candidate.check_identity(binary, record, SHA, env=build)

    def test_the_producing_run_is_recorded_or_refused(self):
        # Review B5: build mode records this run and attempt, release mode the release run.
        binary = self.root / "stalwart"
        binary.write_bytes(BINARY)
        record = self.root / "provenance.json"
        record.write_bytes(provenance())
        for env, expected in (({}, ""), ({"GITHUB_RUN_ID": "1"}, ""),
                              ({"GITHUB_RUN_ID": "x", "GITHUB_RUN_ATTEMPT": "1"}, ""),
                              ({"GITHUB_RUN_ID": "1", "GITHUB_RUN_ATTEMPT": "1",
                                "RELEASE_RUN_ID": "12x"}, digest(BINARY)),
                              ({"GITHUB_RUN_ID": "1", "GITHUB_RUN_ATTEMPT": "1",
                                "RELEASE_RUN_ID": RUN}, ""),
                              ({"GITHUB_RUN_ID": "1", "GITHUB_RUN_ATTEMPT": "1"},
                               digest(BINARY))):
            with self.subTest(env=env, expected=expected), self.assertRaises(Refused):
                ci_candidate.check_identity(binary, record, SHA, expected, env=env)


class ConsumerTests(Files):
    def binary(self, data=BINARY, mode=0o755):
        path = self.root / "stalwart"
        path.write_bytes(data)
        path.chmod(mode)
        return path

    def version(self, source=SHA):
        calls = []

        def answer():
            calls.append(1)
            return f"Stalwart Server fork v0.5.0-beta.1 (upstream v1.2.3 x; source {source}; clean)\n"

        return answer, calls

    def test_the_producers_binary_passes(self):
        answer, calls = self.version()
        ci_candidate.check_consumer(self.binary(), SHA, digest(BINARY), SHA, SHA, answer)
        self.assertEqual(calls, [1])

    def test_a_substituted_binary_is_refused_before_it_runs(self):
        answer, calls = self.version()
        with self.assertRaises(Refused):
            ci_candidate.check_consumer(self.binary(b"other"), SHA, digest(BINARY), SHA, SHA,
                                        answer)
        self.assertEqual(calls, [])

    def test_another_source_or_missing_outputs_are_refused(self):
        answer, calls = self.version()
        for source, sha, workflow, head in ((OTHER, digest(BINARY), SHA, SHA),
                                            (SHA, digest(BINARY), OTHER, SHA),
                                            (SHA, digest(BINARY), SHA, OTHER),
                                            ("", digest(BINARY), SHA, SHA),
                                            (SHA, "", SHA, SHA)):
            with self.subTest(source=source, workflow=workflow, head=head), \
                    self.assertRaises(Refused):
                ci_candidate.check_consumer(self.binary(), source, sha, workflow, head, answer)
        self.assertEqual(calls, [])

    def test_a_binary_of_another_source_or_state_is_refused(self):
        for answer in (self.version(OTHER)[0],
                       lambda: f"Stalwart Server fork v0.5.0 (source {SHA}; dirty)"):
            with self.subTest(answer=answer), self.assertRaises(Refused):
                ci_candidate.check_consumer(self.binary(), SHA, digest(BINARY), SHA, SHA,
                                            answer)

    def test_a_link_or_a_non_executable_is_refused(self):
        with self.assertRaises(Refused):
            ci_candidate.check_consumer(self.binary(mode=0o644), SHA, digest(BINARY), SHA,
                                        SHA, self.version()[0])
        target = self.binary()
        link = self.root / "link"
        link.symlink_to(target)
        with self.assertRaises(Refused):
            ci_candidate.check_consumer(link, SHA, digest(BINARY), SHA, SHA,
                                        self.version()[0])


WRITER_BINARY = b"\x7fELF writer"


class WriterTests(Files):
    """The writer path against a synthetic release with the published names and patched pins."""

    def release(self, members=None, outer=None, sums=None, binary=WRITER_BINARY):
        record = json.dumps({"source_commit": ci_candidate.WRITER_COMMIT,
                             "source_state": "clean",
                             "binary_sha256": digest(WRITER_BINARY)}).encode()
        inner = {"stalwart": binary, "stalwart.provenance.json": record,
                 "stalwart.sigstore.jsonl": b"{}\n"}
        inner["stalwart.sha256"] = (f"{digest(binary)}  stalwart\n"
                                    f"{digest(record)}  stalwart.provenance.json\n").encode()
        if members is not None:
            inner = members(inner)
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            for name, data in inner.items():
                info = tarfile.TarInfo(name)
                info.size = len(data)
                info.mode = 0o755 if name == "stalwart" else 0o644
                archive.addfile(info, io.BytesIO(data))
        download = self.root / "download"
        download.mkdir()
        archive_bytes = buffer.getvalue()
        (download / ci_candidate.WRITER_ARCHIVE).write_bytes(archive_bytes)
        (download / "SHA256SUMS").write_text(
            sums if sums is not None
            else f"{digest(archive_bytes)}  {ci_candidate.WRITER_ARCHIVE}\n")
        (download / "stalwart.provenance.json").write_bytes(outer or record)
        return download, digest(archive_bytes)

    def check(self, download, archive_digest, verify=None):
        calls = []
        with patch.object(ci_candidate, "WRITER_ARCHIVE_SHA256", archive_digest), \
                patch.object(ci_candidate, "WRITER_BINARY_SHA256", digest(WRITER_BINARY)):
            installed = ci_candidate.check_writer(download, self.root / "extract",
                                                  self.root / "out" / "stalwart",
                                                  verify=verify or calls.append)
        return installed, calls

    def test_the_published_release_passes_with_both_attestations(self):
        installed, calls = self.check(*self.release())
        self.assertEqual(installed.read_bytes(), WRITER_BINARY)
        self.assertEqual(len(calls), 2)
        for call in calls:
            self.assertEqual(call[call.index("--source-ref") + 1],
                             "refs/tags/fork-v0.4.0-beta.1")
            self.assertEqual(call[call.index("--source-digest") + 1], ci_candidate.WRITER_COMMIT)
            self.assertEqual(call[call.index("--signer-digest") + 1], ci_candidate.WRITER_COMMIT)
            self.assertIn("--bundle", call)

    def test_the_pinned_values_are_the_published_ones(self):
        self.assertEqual(ci_candidate.WRITER_ARCHIVE_SHA256,
                         "ef9b4c81df9905f64c0ab5ae282b25cf1f52e179b276b0a0ae28f5825de5c7ef")
        self.assertEqual(ci_candidate.WRITER_BINARY_SHA256,
                         "f32b7c5c0c799ba77f78eba3583119743410f31ba502b1688b83ac913d3a3d10")
        self.assertEqual(ci_candidate.WRITER_COMMIT, "adb417777a40658ef54acaf06b527dce8c6f8682")

    def test_another_archive_is_refused(self):
        download, _ = self.release()
        with self.assertRaises(Refused):
            self.check(download, "0" * 64)
        self.assertFalse((self.root / "extract").exists())

    def test_bad_releases_are_refused(self):
        cases = (
            {"sums": f"{'0' * 64}  {ci_candidate.WRITER_ARCHIVE}\n"},
            {"outer": b"{}"},
            {"binary": b"\x7fELF other"},
            {"members": lambda inner: {**inner, "extra": b"x"}},
            {"members": lambda inner: {**inner, "stalwart.sha256": b"0" * 64 + b"  stalwart\n"}},
            {"members": lambda inner: {key: value for key, value in inner.items()
                                       if key != "stalwart.sigstore.jsonl"}},
        )
        for case in cases:
            with self.subTest(case=case):
                download, archive_digest = self.release(**case)
                with self.assertRaises(Refused):
                    self.check(download, archive_digest)
                shutil.rmtree(self.root)
                self.root.mkdir()

    def test_a_path_member_is_refused(self):
        download, archive_digest = self.release(
            members=lambda inner: {("../" + key if key == "stalwart.sigstore.jsonl" else key):
                                   value for key, value in inner.items()})
        with self.assertRaises(Refused):
            self.check(download, archive_digest)

    def test_a_failed_attestation_is_refused(self):
        def fail(command):
            raise Refused("gh attestation failed")

        with self.assertRaises(Refused):
            self.check(*self.release(), verify=fail)
        self.assertFalse((self.root / "out").exists())


if __name__ == "__main__":
    unittest.main()
