# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""Failure controls of the upgrade run's receipt, with the standard library only.

Run with `python3 -B -m unittest discover -s tests/product -p test_upgrade_receipt.py -v`.

A complete synthetic run passes and its receipt carries none of the record's secrets, paths or
addresses; each missing or contradicting piece of evidence fails closed.
"""
import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import tempfile
import unittest

import upgrade_receipt
import upgrade_store

OLD = "67b04788560ad8e0b03a532d380838ff15305cc140205ee550397c3786cca2d6"
NEW = "73e55be631c98b58059f6ae6d2ddee7873d1bc70f8bb7b3d3c0f58f08ceb05aa"
SOURCE = "b93725d2846fdb7eba2a3750aaca26b407183fb2"
WRITER_SOURCE = "adb417777a40658ef54acaf06b527dce8c6f8682"
ARCHIVE = "ef9b4c81df9905f64c0ab5ae282b25cf1f52e179b276b0a0ae28f5825de5c7ef"
SEED = "bb" * 32
SECRETS = ("Secret-Password-1", "o1@upgrade-store.test", "/home/runner/work/state",
           "grant-refresh-token", "private needle text")
INPUTS = {"old_sha256": OLD, "writer_source": WRITER_SOURCE,
          "candidate_sha256": NEW, "candidate_source": SOURCE,
          "candidate_run": "build:4455/1", "writer_archive_sha256": ARCHIVE,
          "harness_outcome": "success"}


def identity(role, source, sha):
    return {**(upgrade_store.WRITER if role == "writer" else upgrade_store.CANDIDATE),
            "source": source, "state": "clean", "sha256": sha,
            "path": SECRETS[2] + "/stalwart"}


def matrix_row(case, evidence="shipping binary"):
    return {"case": case, "control": "served for " + SECRETS[1], "pending": "refused",
            "enrolled": "refused", "effects": "none", "evidence": evidence}


def probe(number, outcome, remaining):
    return {"probe": number, "delay_us": 245674, "ran_ms": 252.1, "status": -9,
            "summary_printed": outcome == "complete", "remaining": remaining,
            "outcome": outcome}


def record():
    accounts = {"o1": {"address": SECRETS[1], "key": False, "mail": "e", "number": 4}}
    for number, name in enumerate(("k1", "k2", "k3"), 1):
        accounts[name] = {"address": f"{name}@upgrade-store.test", "key": True, "number": number}
    return {
        "evidence": "pinned-digest",
        "writer": identity("writer", WRITER_SOURCE, OLD),
        "candidate": identity("candidate", SOURCE, NEW),
        "seed_digest": SEED,
        "negative": {"digest": "cc" * 32,
                     "accounts": {name: {"password": SECRETS[0]} for name in
                                  ("n-control", "n-edited", "n-include-managed",
                                   "n-key-included", "n-reserved")}},
        "lanes": list(upgrade_receipt.LANES),
        "accounts": accounts,
        "base": {"accounts": ["keyalpha", "keybeta", "ordinary"]},
        "vacation": {"accounts": {name: {"password": SECRETS[0]} for name in
                                  ("v-on", "v-off", "v-key-on", "v-key-off", "v-rules")},
                     "rollback": {name: "dd" * 32 for name in
                                  ("calendar", "keyed", "logins", "mail", "scripts")}},
        "o1": {"needle": "eaaaaab", "needle_uid": 1, "decoy": "iaaaaac",
               "needle_text": SECRETS[4]},
        "keys": {name: {"needle": "eaaaaab"} for name in ("k1", "k2", "k3")},
        "production": {"grants": {"normal": {"refresh": SECRETS[3]}}},
        "observations": {
            "matrix": [matrix_row("MDN")],
            "production leak scan": scan(), "matrix leak scan": scan(),
            "vacation replies": reply_rows(),
            "vacation interrupted apply": [probe(1, "complete", 0)],
            "untouched-v1 concurrent delivery": {"answers": 4, "unavailable": 2,
                                                 "unavailable_after": 1, "overlap": True},
        },
    }


def reply_rows():
    """The harness's whole reply plan (external review F11's follow-up), one row per
    (phase, responder, sender kind), each with an address the receipt must not copy."""
    return [{"phase": phase, "responder": label, "sender": kind,
             "enabled": label in upgrade_store.ENABLED, "deliveries": count,
             "replies": int(label in upgrade_store.ENABLED), "address": SECRETS[1]}
            for phase in ("writer", "recompile", "converted")
            for label, kind, _, count in upgrade_store.phase_plan(phase)]


def scan():
    return {"families": {"b": {"values": 10, "unscanned": 0}},
            "hits": {"control-mail c": {"keys": 0, "values": 1}}, "logs": 3,
            "log_controls": {"control-mail": 2},
            "terms": {"keys": 40, "ordinary": {"4": 30}, "controls": {"control-mail": 3}},
            "raw": {"hits": {"control-mail sst": 1}, "control_kinds": {"control-mail": ["sst"]},
                    "kinds": {"sst": {"files": 4, "unscanned": 0}}}}


def log_lines():
    lines = ["writer: fork 0.4.0-beta.1 ...", "step: seed the store with the writer"]
    lines += [f"{key} under the writer: served after 0 unavailable answers, needle eaaaaab"
              for key in ("k1", "k2", "k3")]
    for lane in upgrade_receipt.LANES:
        if lane in upgrade_receipt.DRAIN_LANES:
            lines.append(f"{lane}: Email index queue drained in 1 rounds (P = 2)")
            lines.append(f"{lane}: final calculateTotal query answered total 0")
        if lane in upgrade_receipt.CONTROL_LANES:
            lines.append(f"{lane}: positive control after the reindex: JMAP eaaaaab and IMAP "
                         "UID 1; the decoy never matched")
        for key in upgrade_receipt.EPOCH_LANES.get(lane, ()):
            lines.append(f"{lane}: {key}: served after 0 unavailable answers; the writer's "
                         "state answers cannotCalculateChanges")
        for key in upgrade_receipt.BOUNDARIES.get(lane, ()):
            lines.append(f"{lane}: {key}: no second boundary across the restart")
        if lane == "matrix":
            lines.append("matrix: the control matrix passed, 1 rows")
        if lane == "rollback":
            lines.append(f"rollback: restored the untouched seed (tree sha256 {SEED}) with its "
                         "configuration")
            lines.append("rollback: the old binary on the restored seed: every old login "
                         "read back as recorded; the candidate-only changes are absent")
        if lane == "remedy":
            lines.append("remedy: offline: K1 holds a version 1 manifest again")
        if lane == "v1-destroying":
            lines.append("v1-destroying: the writer's reset was retried after the transient "
                         "read error (store.filesystem-error); offline: a version 1 destroying "
                         "marker names the content head and the 2 old links are kept")
            lines.append("v1-destroying: the candidate retried the reset: the marker and the 2 "
                         "old links are cleared")
        if lane == "vacation":
            lines.append("vacation: interrupted apply: partial stop observed: no (1 probes); "
                         "a partial stop is not shown by this run")
        lines.append(f"seed unchanged after lane {lane}")
    lines.append("PASSED: seed and lanes " + ", ".join(upgrade_receipt.LANES)
                 + " (pinned-digest evidence)")
    return lines


def notes():
    items = [{"kind": "note", "step": f"lane {lane}", "seconds": 1.5}
             for lane in upgrade_receipt.LANES]
    items += [{"kind": "note", "step": f"{lane}: queue drain", "page_size": 2, "rounds": 1,
               "transcript": [{"ids": [], "round": 1, "direct": 2, "left": []}]}
              for lane in upgrade_receipt.DRAIN_LANES]
    return items


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="upgrade-receipt-test-"))

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def write(self, data=None, lines=None, items=None):
        logs = self.root / "logs"
        logs.mkdir(exist_ok=True)
        (logs / "record.json").write_text(json.dumps(record() if data is None else data))
        (logs / "upgrade-store.log").write_text("".join(
            f"2026-12-12T00:00:00Z {line}\n" for line in (log_lines() if lines is None
                                                          else lines)))
        (logs / "evidence.jsonl").write_text("".join(
            json.dumps(item) + "\n" for item in (notes() if items is None else items)))
        return logs

    def receipt(self, **kwargs):
        return upgrade_receipt.build(self.write(**kwargs), INPUTS)

    def assertFails(self, receipt, text):
        self.assertTrue(any(text in problem for problem in receipt["problems"]),
                        receipt["problems"])

    def test_the_lane_list_is_the_harness_list(self):
        self.assertEqual(list(upgrade_receipt.LANES), list(upgrade_store.LANES))

    def test_a_complete_run_passes_and_carries_no_secret(self):
        receipt = self.receipt()
        self.assertEqual(receipt["problems"], [])
        text = json.dumps(receipt)
        for secret in SECRETS + ("password", "address", "path", "refresh"):
            self.assertNotIn(secret, text)
        self.assertEqual(receipt["queue"][0]["total"], 0)
        self.assertEqual(receipt["rollback"]["restored_digest"], SEED)

    def test_the_command_writes_the_receipt_and_exits_by_its_problems(self):
        logs = self.write()
        output = self.root / "receipt.json"
        arguments = ["--log-dir", str(logs), "--output", str(output), "--old-sha256", OLD,
                     "--writer-source", WRITER_SOURCE, "--writer-archive-sha256", ARCHIVE,
                     "--candidate-run", "release:987", "--harness-outcome", "success",
                     "--candidate-sha256", NEW, "--candidate-source", SOURCE]
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(upgrade_receipt.main(arguments), 0)
        written = json.loads(output.read_text())
        self.assertEqual(written["verdict"], "PASSED")
        self.assertEqual(written["inputs"]["candidate_run"], "release:987")
        output.unlink()
        arguments[arguments.index(NEW)] = "ee" * 32
        with contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(upgrade_receipt.main(arguments), 1)
        with contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            upgrade_receipt.main(arguments[:-1] + ["not a commit"])
        # External review F10: the writer's source is a required, well-formed commit.
        at = arguments.index("--writer-source")
        for edited in (arguments[:at] + arguments[at + 2:],
                       arguments[:at + 1] + ["adb417777"] + arguments[at + 2:]):
            with self.subTest(edited=edited[at:at + 2]), \
                    contextlib.redirect_stdout(io.StringIO()), \
                    contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                upgrade_receipt.main(edited)
        # Fix review R2: so is the writer archive's digest.
        at = arguments.index("--writer-archive-sha256")
        for edited in (arguments[:at] + arguments[at + 2:],
                       arguments[:at + 1] + ["ef9b4c81"] + arguments[at + 2:],
                       arguments[:at + 1] + [ARCHIVE.upper()] + arguments[at + 2:]):
            with self.subTest(edited=edited[at:at + 2]), \
                    contextlib.redirect_stdout(io.StringIO()), \
                    contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                upgrade_receipt.main(edited)
        output.unlink()
        arguments[arguments.index("ee" * 32)] = NEW
        edited = arguments[:at + 1] + ["ee" * 32] + arguments[at + 2:]
        with contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(upgrade_receipt.main(edited), 1)
        self.assertEqual(json.loads(output.read_text())["problems"],
                         ["the writer archive's digest is not the published archive's"])

    def test_missing_files_fail(self):
        for name in ("record.json", "upgrade-store.log", "evidence.jsonl"):
            with self.subTest(name=name):
                logs = self.write()
                os.unlink(logs / name)
                receipt = upgrade_receipt.build(logs, INPUTS)
                self.assertFails(receipt, "missing " + name)

    def test_a_failed_or_unfinished_run_fails(self):
        lines = log_lines()
        self.assertFails(self.receipt(lines=lines[:-1] + ["FAILED: lane remedy"]),
                         "verdict is FAILED")
        self.assertFails(self.receipt(lines=lines[:-1]), "verdict is missing")

    def test_the_identities_are_the_harness_constants(self):
        self.assertEqual(upgrade_receipt.EXPECTED, {"writer": upgrade_store.WRITER,
                                                    "candidate": upgrade_store.CANDIDATE})

    def test_another_binary_fails(self):
        for role, key, value in (("writer", "sha256", NEW), ("candidate", "sha256", OLD),
                                 ("candidate", "source", "f" * 40),
                                 ("candidate", "state", "dirty")):
            with self.subTest(role=role, key=key):
                data = record()
                data[role][key] = value
                self.assertFails(self.receipt(data=data), f"the {role}")
        data = record()
        data["evidence"] = "development"
        self.assertFails(self.receipt(data=data), "evidence class")

    def test_every_identity_field_of_both_binaries_is_checked(self):
        # External review F10: each field absent, or another well-formed value.
        others = {"fork": "0.4.0-beta.2", "upstream": "v1.2.2", "upstream_commit": "c" * 40,
                  "source": "f" * 40, "state": "dirty", "sha256": "ee" * 32}
        for role in ("writer", "candidate"):
            for key in upgrade_receipt.IDENTITY:
                for edit in ("missing", "other"):
                    with self.subTest(role=role, key=key, edit=edit):
                        data = record()
                        if edit == "missing":
                            del data[role][key]
                        else:
                            data[role][key] = others[key]
                        self.assertFails(self.receipt(data=data), f"the {role}")
        # The other role's value is not this role's.
        for key in ("fork", "upstream", "upstream_commit"):
            with self.subTest(swapped=key):
                data = record()
                data["writer"][key] = data["candidate"][key]
                self.assertFails(self.receipt(data=data), f"the writer's {key}")

    def test_the_writers_expected_source_is_required(self):
        logs = self.write()
        for value, problem in ((None, "the writer's expected source was not given"),
                               ("adb417777", "the writer's expected source was not given"),
                               ("f" * 40, "the writer's source is not the expected one")):
            with self.subTest(value=value):
                receipt = upgrade_receipt.build(logs, dict(INPUTS, writer_source=value))
                self.assertFails(receipt, problem)
        inputs = dict(INPUTS)
        del inputs["writer_source"]
        self.assertFails(upgrade_receipt.build(logs, inputs),
                         "the writer's expected source was not given")
        data = record()
        del data["writer"]["source"]
        self.assertFails(self.receipt(data=data), "the writer's source is not the expected one")
        # Fix review R2: the expected source is the published writer's, whatever the record says.
        data = record()
        data["writer"]["source"] = "f" * 40
        receipt = upgrade_receipt.build(self.write(data=data),
                                        dict(INPUTS, writer_source="f" * 40))
        self.assertEqual(receipt["problems"],
                         ["the writer's expected source is not the published writer's"])

    def test_the_writer_archives_digest_is_required(self):
        # Fix review R2: absent, malformed, or a well-formed digest of another archive.
        logs = self.write()
        for value, problem in ((None, "the writer archive's digest was not given"),
                               ("ef9b4c81", "the writer archive's digest was not given"),
                               (ARCHIVE.upper(), "the writer archive's digest was not given"),
                               (ARCHIVE + "\n", "the writer archive's digest was not given"),
                               ("ee" * 32,
                                "the writer archive's digest is not the published archive's")):
            with self.subTest(value=value):
                receipt = upgrade_receipt.build(logs, dict(INPUTS, writer_archive_sha256=value))
                self.assertFails(receipt, problem)
        inputs = dict(INPUTS)
        del inputs["writer_archive_sha256"]
        self.assertFails(upgrade_receipt.build(logs, inputs),
                         "the writer archive's digest was not given")
        self.assertEqual(upgrade_receipt.WRITER_ARCHIVE_SHA256, ARCHIVE)
        self.assertEqual(upgrade_receipt.WRITER_SOURCE, WRITER_SOURCE)

    def test_a_missing_lane_or_lane_check_fails(self):
        data = record()
        data["lanes"] = data["lanes"][:-1]
        self.assertFails(self.receipt(data=data), "every lane")
        lines = [line for line in log_lines() if line != "seed unchanged after lane matrix"]
        self.assertFails(self.receipt(lines=lines), "unchanged after every lane")

    def test_queue_and_epoch_evidence_is_required(self):
        cases = (("production: final calculateTotal", "lane production: the index queue"),
                 ("rollback: Email index queue drained", "lane rollback: the index queue"),
                 ("gate: positive control", "lane gate: O1's positive control"),
                 ("cutover: k2: served after", "lane cutover: k2's change boundary"),
                 ("production: base-keybeta: no second", "lane production: base-keybeta has"),
                 ("k3 under the writer", "k3: the writer's served id"))
        for prefix, problem in cases:
            with self.subTest(prefix=prefix):
                lines = [line for line in log_lines() if not line.startswith(prefix)]
                self.assertFails(self.receipt(lines=lines), problem)
        lines = [line.replace("answered total 0", "answered total 3") for line in log_lines()]
        self.assertFails(self.receipt(lines=lines), "the index queue drain")
        items = notes()
        items[-1]["transcript"] = [{"ids": ["x"], "round": 1}]
        self.assertFails(self.receipt(items=items), "lane remedy: the index queue")
        lines = [line.replace("JMAP eaaaaab", "JMAP iaaaaac") for line in log_lines()]
        self.assertFails(self.receipt(lines=lines), "O1's positive control")

    def test_rollback_and_remedy_evidence_is_required(self):
        lines = [line.replace(SEED, "ff" * 32) for line in log_lines()]
        self.assertFails(self.receipt(lines=lines), "did not restore the sealed seed")
        for prefix, problem in (("rollback: the old binary", "old-binary readback"),
                                ("remedy: offline", "version 1 manifest")):
            with self.subTest(prefix=prefix):
                lines = [line for line in log_lines() if not line.startswith(prefix)]
                self.assertFails(self.receipt(lines=lines), problem)
        data = record()
        data["vacation"]["rollback"] = {}
        self.assertFails(self.receipt(data=data), "recorded views")

    def test_a_negative_seed_without_every_account_fails(self):
        data = record()
        del data["negative"]["accounts"]["n-reserved"]
        self.assertFails(self.receipt(data=data), "a seed fixture is missing accounts")

    def test_matrix_leak_and_vacation_evidence_is_required(self):
        lines = [line for line in log_lines() if "control matrix passed" not in line]
        self.assertFails(self.receipt(lines=lines), "control matrix")
        for change in ({"unscanned": 1}, {"hits": {}}, {"raw": {"kinds": {}, "hits": {}}}):
            with self.subTest(change=change):
                data = record()
                if "unscanned" in change:
                    data["observations"]["matrix leak scan"]["families"]["b"]["unscanned"] = 1
                else:
                    data["observations"]["matrix leak scan"].update(change)
                self.assertFails(self.receipt(data=data), "lane matrix: the leak scan")
        data = record()
        del data["observations"]["production leak scan"]
        self.assertFails(self.receipt(data=data), "lane production: the leak scan")
        data = record()
        data["observations"]["vacation replies"] = []
        self.assertFails(self.receipt(data=data), "vacation reply counts")
        data = record()
        data["observations"]["vacation interrupted apply"] = []
        self.assertFails(self.receipt(data=data), "interrupted apply")

    def test_the_review_waves_evidence_is_required(self):
        for prefix, problem in (("v1-destroying: the writer's", "destroying marker"),
                                ("v1-destroying: the candidate", "destroying marker"),
                                ("vacation: interrupted apply: partial", "partial-stop line")):
            with self.subTest(prefix=prefix):
                lines = [line for line in log_lines() if not line.startswith(prefix)]
                self.assertFails(self.receipt(lines=lines), problem)
        lines = [line.replace("the 2 old links are cleared", "the 1 old links are cleared")
                 for line in log_lines()]
        self.assertFails(self.receipt(lines=lines), "destroying marker")
        data = record()
        del data["observations"]["untouched-v1 concurrent delivery"]
        self.assertFails(self.receipt(data=data), "concurrent delivery")
        data = record()
        del data["observations"]["untouched-v1 concurrent delivery"]["overlap"]
        self.assertFails(self.receipt(data=data), "concurrent delivery")
        data = record()
        data["observations"]["untouched-v1 concurrent delivery"]["answers"] = 1
        self.assertFails(self.receipt(data=data), "concurrent delivery")
        # A rebuild finished within the first request (no unavailable answer, no overlap) is
        # what the design allows; the receipt records it.
        data = record()
        data["observations"]["untouched-v1 concurrent delivery"].update(
            unavailable=0, unavailable_after=0, overlap=False)
        receipt = self.receipt(data=data)
        self.assertEqual(receipt["problems"], [])
        self.assertIs(receipt["concurrent_delivery"]["overlap"], False)
        for lane, change in (("production", {"control_kinds": {"control-mail": ["blob"]}}),
                             ("matrix", {"log_controls": {}}),
                             ("matrix", {"terms": {"keys": 4, "ordinary": {},
                                                   "controls": {"x": 1}}}),
                             ("production", {"terms": {"keys": 4, "ordinary": {"4": 1},
                                                       "controls": {}}})):
            with self.subTest(lane=lane, change=change):
                data = record()
                scan_ = data["observations"][f"{lane} leak scan"]
                if "control_kinds" in change:
                    scan_["raw"]["control_kinds"] = change["control_kinds"]
                else:
                    scan_.update(change)
                self.assertFails(self.receipt(data=data), f"lane {lane}: the leak scan")
        data = record()
        data["observations"]["matrix leak scan"]["raw"]["control_kinds"] = {
            "control-mail": ["blob"]}
        self.assertEqual(self.receipt(data=data)["problems"], [])

    # External review F11: each row's fields, the phase set, the probe count and the
    # partial-stop flag.
    def test_an_incomplete_matrix_row_fails(self):
        for change in ({}, {"case": None}, {"evidence": ""}, {"control": None},
                       {"effects": ""}, {"pending": 3}):
            with self.subTest(change=change):
                data = record()
                row = data["observations"]["matrix"][0]
                if change:
                    for key, value in change.items():
                        if value is None:
                            del row[key]
                        else:
                            row[key] = value
                else:
                    data["observations"]["matrix"] = [{}]
                self.assertFails(self.receipt(data=data), "the control matrix's row 1")

    def test_an_incomplete_reply_row_fails(self):
        for key, _ in upgrade_receipt.REPLY_FIELDS:
            with self.subTest(key=key):
                data = record()
                del data["observations"]["vacation replies"][1][key]
                self.assertFails(self.receipt(data=data), "the vacation reply row 2")
        data = record()
        data["observations"]["vacation replies"] = [
            {"phase": phase} for phase in ("writer", "converted", "recompile")]
        self.assertFails(self.receipt(data=data), "the vacation reply row 1 is incomplete")
        data = record()
        data["observations"]["vacation replies"].append(7)
        self.assertFails(self.receipt(data=data), "the vacation reply counts")

    def test_the_reply_phases_are_exactly_the_harness_phases(self):
        for phases in (("writer", "converted", "other"), ("writer", "converted", "converted"),
                       ("writer", "converted", "recompile", "x")):
            with self.subTest(phases=phases):
                data = record()
                template = data["observations"]["vacation replies"][0]
                data["observations"]["vacation replies"] = [dict(template, phase=phase)
                                                            for phase in phases]
                self.assertFails(self.receipt(data=data), "vacation reply phases")

    # External review F11's follow-up: the rows are the harness's plan, as a multiset of
    # (phase, responder, sender), whatever the observed list's own length says.
    def test_the_reply_plan_is_the_harness_plan(self):
        plan = [(phase, label, kind) for phase in ("writer", "recompile", "converted")
                for label, kind, _, _ in upgrade_store.phase_plan(phase)]
        self.assertEqual(sorted(upgrade_receipt.REPLY_PLAN), sorted(plan))
        self.assertEqual(len(upgrade_receipt.REPLY_PLAN), 19)

    def test_the_reply_rows_are_the_harness_plan(self):
        def where(rows, phase, responder, sender):
            return next(number for number, row in enumerate(rows)
                        if (row["phase"], row["responder"], row["sender"])
                        == (phase, responder, sender))

        key_fresh = ("converted", "v-key-on", "fresh")
        # A whole row removed, all three phases remaining.
        data = record()
        replies = data["observations"]["vacation replies"]
        del replies[where(replies, *key_fresh)]
        receipt = self.receipt(data=data)
        self.assertEqual(receipt["problems"],
                         ["the vacation reply rows are not the harness's plan"])
        # A row replaced by a duplicate of another.
        data = record()
        replies = data["observations"]["vacation replies"]
        replies[where(replies, *key_fresh)] = dict(
            replies[where(replies, "converted", "v-on", "fresh")])
        self.assertEqual(self.receipt(data=data)["problems"],
                         ["the vacation reply rows are not the harness's plan"])
        # An extra row, a duplicate or a responder outside the plan.
        for extra in (("converted", "v-on", "fresh"), ("writer", "v-on", "fresh"),
                      ("recompile", "v-other", "answered")):
            with self.subTest(extra=extra):
                data = record()
                replies = data["observations"]["vacation replies"]
                replies.append(dict(replies[0], phase=extra[0], responder=extra[1],
                                    sender=extra[2]))
                self.assertEqual(self.receipt(data=data)["problems"],
                                 ["the vacation reply rows are not the harness's plan"])
        # The plan's order is not checked; only the multiset.
        data = record()
        data["observations"]["vacation replies"].reverse()
        self.assertEqual(self.receipt(data=data)["problems"], [])

    def test_an_incomplete_probe_fails(self):
        for key, _ in upgrade_receipt.PROBE_FIELDS:
            with self.subTest(key=key):
                data = record()
                del data["observations"]["vacation interrupted apply"][0][key]
                self.assertFails(self.receipt(data=data), "probe 1 is incomplete")
        for change in ({"outcome": "failed"}, {"probe": 2}):
            with self.subTest(change=change):
                data = record()
                data["observations"]["vacation interrupted apply"][0].update(change)
                self.assertFails(self.receipt(data=data), "probe 1 is incomplete")
        data = record()
        data["observations"]["vacation interrupted apply"] = [{}]
        self.assertFails(self.receipt(data=data), "probe 1 is incomplete")

    def test_the_probe_count_and_partial_flag_agree_with_the_probes(self):
        line = "vacation: interrupted apply: partial stop observed: no (1 probes)"
        for old, new, problem in (
                ("(1 probes)", "(40 probes)", "logged probe count"),
                ("(1 probes)", "(0 probes)", "logged probe count"),
                ("observed: no", "observed: yes", "contradicts its probes")):
            with self.subTest(new=new):
                lines = [entry.replace(old, new) if entry.startswith(line) else entry
                         for entry in log_lines()]
                self.assertFails(self.receipt(lines=lines), problem)
        data = record()
        data["observations"]["vacation interrupted apply"] = [probe(1, "complete", 0),
                                                              probe(2, "partial", 32)]
        lines = [entry.replace("(1 probes)", "(2 probes)") for entry in log_lines()]
        self.assertFails(self.receipt(data=data, lines=lines), "contradicts its probes")
        # A run that observed a partial stop, and one that did not, both pass.
        lines = [entry.replace("observed: no (1 probes)", "observed: yes (2 probes)")
                 for entry in log_lines()]
        self.assertEqual(self.receipt(data=data, lines=lines)["problems"], [])
        receipt = self.receipt()
        self.assertEqual(receipt["problems"], [])
        self.assertIs(receipt["vacation"]["partial_stop_observed"], False)

    def test_a_value_outside_the_alphabet_is_refused_and_not_copied(self):
        data = record()
        data["observations"]["matrix"][0]["case"] = "MDN <x>"
        receipt = upgrade_receipt.scrub(self.receipt(data=data))
        self.assertFails(receipt, "outside the receipt's alphabet")
        self.assertNotIn("<x>", json.dumps(receipt))

    def test_credential_shaped_text_is_refused_without_a_newline(self):
        # Review B3: these strings are all inside the alphabet and hold no newline.
        for text in ("Authorization: Basic abc=", "bearer abc", "MDN basic",
                     "q" * 30, "Zm9vYmFyYmF6cXV4cXV1eHF1dXg=", "x" * 23 + "/" + "y" * 10):
            with self.subTest(text=text):
                data = record()
                data["observations"]["matrix"][0]["case"] = text
                receipt = upgrade_receipt.scrub(self.receipt(data=data))
                self.assertFails(receipt, "credential-shaped")
                self.assertNotIn(text, json.dumps(receipt))
        data = record()
        data["writer"]["sha256"] = "Zm9vYmFyYmF6cXV4cXV1eHF1dXg="
        self.assertFails(self.receipt(data=data), "binaries.writer.sha256: not a digest")

    def test_a_trailing_newline_is_refused(self):
        # Review B8: whole-string matches, so `$` before a final newline does not pass.
        data = record()
        data["observations"]["matrix"][0]["case"] = "MDN\n"
        self.assertFails(self.receipt(data=data), "outside the receipt's alphabet")
        data = record()
        data["seed_digest"] = SEED + "\n"
        self.assertFails(self.receipt(data=data), "the seed digest is missing")
        logs = self.write()
        for flag, value in (("--old-sha256", OLD + "\n"), ("--candidate-source", SOURCE + "\n"),
                            ("--writer-source", WRITER_SOURCE + "\n"),
                            ("--writer-archive-sha256", ARCHIVE + "\n"),
                            ("--candidate-run", "build:1/1\n"),
                            ("--harness-outcome", "success\n")):
            with self.subTest(flag=flag), contextlib.redirect_stdout(io.StringIO()), \
                    contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                upgrade_receipt.main(["--log-dir", str(logs), "--output",
                                      str(self.root / "unused.json"), "--old-sha256", OLD,
                                      "--writer-source", WRITER_SOURCE,
                                      "--writer-archive-sha256", ARCHIVE,
                                      "--candidate-sha256", NEW, "--candidate-source", SOURCE,
                                      flag, value])

    def test_copied_fields_are_typed_scalars(self):
        # Review B3: a nested object or a value of another type where a scalar is expected.
        for path, value in ((("evidence",), {"a": 1}),
                            (("o1", "needle_uid"), "1"),
                            (("observations", "vacation replies", 0, "replies"), [1]),
                            (("observations", "vacation replies", 0, "enabled"), "yes"),
                            (("observations", "matrix", 0, "evidence"), {"text": "x"}),
                            (("observations", "untouched-v1 concurrent delivery", "answers"),
                             True),
                            (("observations", "production leak scan", "logs"), {"n": 3}),
                            (("observations", "production leak scan", "terms", "keys"), 4.5),
                            (("observations", "vacation interrupted apply", 0, "outcome"),
                             ["complete"])):
            with self.subTest(path=path):
                data = record()
                target = data
                for key in path[:-1]:
                    target = target[key]
                target[path[-1]] = value
                receipt = self.receipt(data=data)
                self.assertFails(receipt, "not a ")
                self.assertNotIsInstance(json.loads(json.dumps(receipt)), str)
                for problem in receipt["problems"]:
                    self.assertNotIn("{", problem)

    def test_a_missing_drain_note_fails(self):
        # Review B4: the drain's line without its note is not evidence of an empty last page.
        for items in ([item for item in notes() if item["step"] != "gate: queue drain"],
                      [dict(item, transcript=[]) if item["step"] == "gate: queue drain"
                       else item for item in notes()],
                      [dict(item, transcript="none") if item["step"] == "gate: queue drain"
                       else item for item in notes()]):
            with self.subTest(items=len(items)):
                self.assertFails(self.receipt(items=items),
                                 "lane gate: the index queue drain or its zero total is missing")

    def test_each_drain_records_its_direct_reads(self):
        # Fix review R13: the last round's direct partition reads, above zero, with nothing left.
        receipt = self.receipt()
        self.assertEqual([(item["direct"], item["left"]) for item in receipt["queue"]],
                         [(2, 0)] * len(upgrade_receipt.DRAIN_LANES))
        problem = "lane production: the drain's direct partition reads are missing or found work"
        for change, extra in (({"direct": None}, None), ({"direct": 0}, None),
                              ({"left": [{"id": "e", "status": "queued"}]}, None),
                              ({"left": None}, None), ({"direct": "7"}, "direct: not a int"),
                              ({"direct": True}, "direct: not a int"),
                              ({"left": 0}, "left: not a list")):
            with self.subTest(change=change):
                items = notes()
                last = next(item for item in items
                            if item["step"] == "production: queue drain")["transcript"][-1]
                for key, value in change.items():
                    if value is None:
                        del last[key]
                    else:
                        last[key] = value
                receipt = self.receipt(items=items)
                self.assertFails(receipt, problem)
                if extra:
                    self.assertFails(receipt, "production queue drain." + extra)
                self.assertEqual([item for item in receipt["problems"]
                                  if item.startswith("lane ")], [problem])
        # An earlier round's reads do not count: only the last round's.
        items = notes()
        for item in items:
            if item["step"] == "gate: queue drain":
                item["transcript"] = [{"ids": [], "round": 1, "direct": 2, "left": []},
                                      {"ids": [], "round": 2}]
        self.assertFails(self.receipt(items=items),
                         "lane gate: the drain's direct partition reads are missing")

    def test_the_harness_outcome_and_producing_run_are_required(self):
        # Reviews B12 and B5.
        logs = self.write()
        for outcome in ("failure", "cancelled", "1", None):
            with self.subTest(outcome=outcome):
                receipt = upgrade_receipt.build(logs, dict(INPUTS, harness_outcome=outcome))
                self.assertFails(receipt, "the harness step")
        for outcome in ("success", "0"):
            receipt = upgrade_receipt.build(logs, dict(INPUTS, harness_outcome=outcome))
            self.assertEqual(receipt["problems"], [])
        receipt = upgrade_receipt.build(logs, dict(INPUTS, candidate_run=None))
        self.assertFails(receipt, "the producing run is missing")
        for run in ("build:4455/1", "release:987", "local"):
            with self.subTest(run=run):
                self.assertEqual(upgrade_receipt.build(logs, dict(INPUTS, candidate_run=run))
                                 ["problems"], [])
        for run in ("4455/1", "build:4455", "release:9/1", "build:x/1"):
            with self.subTest(run=run), contextlib.redirect_stdout(io.StringIO()), \
                    contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                upgrade_receipt.main(["--log-dir", str(logs), "--output",
                                      str(self.root / "unused.json"), "--old-sha256", OLD,
                                      "--writer-source", WRITER_SOURCE,
                                      "--writer-archive-sha256", ARCHIVE,
                                      "--candidate-sha256", NEW, "--candidate-source", SOURCE,
                                      "--candidate-run", run])

if __name__ == "__main__":
    unittest.main()
