#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""The two-binary upgrade run's receipt: the whitelisted summary CI keeps.

Run after `upgrade_store.py` with
    python3 -I tests/product/upgrade_receipt.py --log-dir DIR --output FILE \\
        --old-sha256 OLD --writer-source WRITER --candidate-sha256 NEW --candidate-source SHA \\
        --writer-archive-sha256 ARCHIVE --candidate-run RUN --harness-outcome OUTCOME

WRITER and SHA are the commits the writer and the candidate were built from; WRITER must be the
published writer's commit and ARCHIVE its Linux archive's SHA-256 (the constants below).

RUN is the run that produced the candidate (`build:<run>/<attempt>`, `release:<run>`, or `local`
for a run outside CI); OUTCOME is the harness step's outcome (`success`, `failure`, ...) or exit
status.

It reads the harness's sanitized `record.json`, `evidence.jsonl` and `upgrade-store.log` from
DIR (the harness's redactor has already removed passwords, grants and addresses from them) and
writes only counts, synthetic ids, sources and digests, queue and epoch results (with each drain's
direct partition reads, counted), vacation counts and rollback results, each taken from a fixed field or a fixed harness line. What keeps
credentials out is that field list first: no password, grant, key, address, raw authentication,
message or event content, configuration or store image is a field. Each copied field is then
typed (a string, an integer, a number or a boolean where one is expected; never an object or a
list), and every string must be in a small alphabet, matched whole, with no `Authorization`,
`Basic` or `Bearer` and no run of 24 or more token characters, except the digest and commit
fields, which must be exactly hexadecimal. It writes the receipt even for a failed run, and exits
1 when the run or the harness step did not pass, when either binary's identity (fork version,
upstream tag and commit, source, clean state, digest) is missing or not the expected one, or
when any expected piece of evidence is missing or incomplete, among them a vacation reply row
set other than the harness's plan (fail closed). Standard library only.
"""
import argparse
import json
import os
from pathlib import Path
import re
import sys

FORMAT = "upgrade-store-receipt 1"
# upgrade_store.LANES, in order (a unit test keeps the two equal).
LANES = ("gate", "untouched-v1", "v1-destroying", "cutover", "production", "matrix", "vacation",
         "negative", "rollback", "remedy")
# The lanes that drain the Email index queue after an operator reindex, that check O1's
# positive control, and the key accounts each lane rebuilds (one change boundary each).
DRAIN_LANES = ("gate", "cutover", "production", "matrix", "rollback", "remedy")
CONTROL_LANES = ("gate", "cutover", "production")
EPOCH_LANES = {
    "gate": ("k1", "k2"),
    "untouched-v1": ("k1", "k2", "k3"),
    "cutover": ("k1", "k2"),
    "production": ("k1", "k2", "k3", "base-keyalpha", "base-keybeta"),
    "remedy": ("k1",),
}
# The rebuilt accounts each lane restarts over (the gate destroys K3 and restarts with K1).
BOUNDARIES = {
    "gate": ("k1",),
    "untouched-v1": ("k1", "k2", "k3"),
    "cutover": ("k1", "k2"),
    "production": ("k1", "k2", "k3", "base-keyalpha", "base-keybeta"),
}
LEAK_LANES = ("production", "matrix")
IDENTITY = ("fork", "upstream", "upstream_commit", "source", "state", "sha256")
# upgrade_store.WRITER and CANDIDATE (a unit test keeps them equal): the fixed identity fields.
# The sources and digests are the command's inputs.
EXPECTED = {
    "writer": {"fork": "0.4.0-beta.1", "upstream": "v1.0.3",
               "upstream_commit": "8b32686532d34623e9ce8e1237cf2bed9554af38"},
    "candidate": {"fork": "0.5.0-beta.1", "upstream": "v1.2.3",
                  "upstream_commit": "a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e"},
}
# The published writer, `release-0.4.0-beta-1`: its source commit and its Linux archive's SHA-256
# (`ci_candidate.WRITER_COMMIT` and `WRITER_ARCHIVE_SHA256`, `product_workflow.WRITER_SOURCE` and
# `WRITER_ARCHIVE_SHA256`; scripts/tests/test_gates.py keeps them equal).
WRITER_SOURCE = "adb417777a40658ef54acaf06b527dce8c6f8682"
WRITER_ARCHIVE_SHA256 = "ef9b4c81df9905f64c0ab5ae282b25cf1f52e179b276b0a0ae28f5825de5c7ef"
ROLE_INPUTS = {"writer": ("writer_source", "old_sha256"),
               "candidate": ("candidate_source", "candidate_sha256")}
# The fields the harness writes for each row (upgrade_matrix.Matrix.row, upgrade_store's
# reply_round and interrupted_apply), and the reply phases of the vacation lane.
MATRIX_FIELDS = ("case", "control", "pending", "enrolled", "effects", "evidence")
REPLY_FIELDS = (("phase", (str,)), ("responder", (str,)), ("sender", (str,)),
                ("enabled", (bool,)), ("deliveries", (int,)), ("replies", (int,)))
PROBE_FIELDS = (("probe", (int,)), ("delay_us", (int,)), ("ran_ms", (int, float)),
                ("status", (int,)), ("summary_printed", (bool,)), ("remaining", (int,)),
                ("outcome", (str,)))
PHASES = {"writer", "recompile", "converted"}
# The vacation lane's reply plan, (phase, responder, sender kind) for each row reply_round writes:
# upgrade_store.phase_plan for each phase (a unit test keeps them equal). The rows must be this
# multiset, so a removed, duplicated or extra row fails even while every phase remains.
REPLY_PLAN = (
    ("writer", "v-on", "answered"), ("writer", "v-key-on", "answered"),
    ("writer", "v-off", "answered"), ("writer", "v-key-off", "answered"),
    ("writer", "v-rules", "answered"),
    ("recompile", "v-on", "answered"), ("recompile", "v-on", "fresh"),
    ("recompile", "v-key-on", "answered"), ("recompile", "v-key-on", "fresh"),
    ("recompile", "v-off", "answered"), ("recompile", "v-key-off", "answered"),
    ("recompile", "v-rules", "answered"),
    ("converted", "v-on", "answered"), ("converted", "v-on", "fresh"),
    ("converted", "v-key-on", "answered"), ("converted", "v-key-on", "fresh"),
    ("converted", "v-off", "answered"), ("converted", "v-key-off", "answered"),
    ("converted", "v-rules", "answered"),
)
OUTCOMES = {"partial", "before", "complete"}
WRITER_KEYS = ("k1", "k2", "k3")

LINE = re.compile(r"^\S+ (?P<text>.*)$")
VERDICT = re.compile(r"^(?P<word>PASSED|FAILED|HARNESS ERROR): ")
UNCHANGED = re.compile(r"^seed unchanged after lane (?P<lane>[a-z0-9-]+)$")
DRAINED = re.compile(r"^(?P<lane>[a-z0-9-]+): Email index queue drained in (?P<rounds>\d+) "
                     r"rounds \(P = (?P<page>\d+)\)$")
TOTAL = re.compile(r"^(?P<lane>[a-z0-9-]+): final calculateTotal query answered total "
                   r"(?P<total>\d+)$")
CONTROL = re.compile(r"^(?P<lane>[a-z0-9-]+): positive control after the reindex: JMAP "
                     r"(?P<email>[a-z0-9]+) and IMAP UID (?P<uid>\d+); the decoy never matched$")
EPOCH = re.compile(r"^(?P<lane>[a-z0-9-]+): (?P<account>[a-z0-9-]+): served after (?P<n>\d+) "
                   r"unavailable answers; the writer's state answers cannotCalculateChanges$")
BOUNDARY = re.compile(r"^(?P<lane>[a-z0-9-]+): (?P<account>[a-z0-9-]+): no second boundary "
                      r"across the restart$")
WRITER_SERVED = re.compile(r"^(?P<account>k[0-9]) under the writer: served after (?P<n>\d+) "
                           r"unavailable answers, needle (?P<email>[a-z0-9]+)$")
RESTORED = re.compile(r"^rollback: restored the untouched seed \(tree sha256 "
                      r"(?P<digest>[0-9a-f]{64})\) with its configuration$")
ROLLBACK_READ = re.compile(r"^rollback: the old binary on the restored seed: .* read back as "
                           r"recorded; the candidate-only changes are absent$")
REMEDY_V1 = re.compile(r"^remedy: offline: K1 holds a version 1 manifest again$")
MATRIX_PASSED = re.compile(r"^matrix: the control matrix passed, (?P<rows>\d+) rows$")
MARKER = re.compile(r"^v1-destroying: the writer's reset was retried after the transient read "
                    r"error \(store\.filesystem-error\); offline: a version 1 destroying marker "
                    r"names the content head and the (?P<links>\d+) old links are kept$")
CLEARED = re.compile(r"^v1-destroying: the candidate retried the reset: the marker and the "
                     r"(?P<links>\d+) old links are cleared$")
PARTIAL = re.compile(r"^vacation: interrupted apply: partial stop observed: (?P<seen>yes|no) "
                     r"\((?P<probes>\d+) probes\)")

# Every string a receipt may carry: ids, digests, versions and fixed labels, matched whole.
SAFE = re.compile(r"[A-Za-z0-9 _.,:;()'/=+-]{0,120}")
HEX = re.compile(r"[0-9a-f]{64}")
COMMIT = re.compile(r"[0-9a-f]{40}")
RUN = re.compile(r"build:[0-9]{1,20}/[0-9]{1,5}|release:[0-9]{1,20}|local")
OUTCOME = re.compile(r"success|failure|cancelled|skipped|[0-9]{1,3}")
# Review B3: credential-shaped text the alphabet admits. A digest or commit field (by key) must be
# exactly hexadecimal instead.
CREDENTIAL = re.compile(r"(?i)\b(authorization|basic|bearer)\b|[A-Za-z0-9+/=_-]{24,}")
DIGEST_KEYS = {"sha256": (HEX,), "source": (COMMIT,), "upstream_commit": (COMMIT,),
               "digest": (HEX,), "negative_digest": (HEX,), "restored_digest": (HEX,),
               "old_sha256": (HEX,), "candidate_sha256": (HEX,), "candidate_source": (COMMIT,),
               "writer_source": (COMMIT,), "writer_archive_sha256": (HEX,)}
STR, INT, NUM, BOOL = (str,), (int,), (int, float), (bool,)


class Copier:
    """Copies a field only as the scalar type it should be; anything else is refused."""

    def __init__(self):
        self.problems = []

    def __call__(self, value, kinds, label):
        if value is None:
            return None
        if any(type(value) is kind for kind in kinds):
            return value
        self.problems.append(f"{label}: not a {' or '.join(kind.__name__ for kind in kinds)}")
        return None

    def count(self, value, label):
        """A JSON object or list's length, or a refusal."""
        if value is None:
            return 0
        if isinstance(value, (dict, list)):
            return len(value)
        self.problems.append(f"{label}: not an object or a list")
        return 0


def read_inputs(log_dir):
    """record, evidence notes and harness lines; a missing or unreadable file is absent."""
    log_dir = Path(log_dir)
    try:
        record = json.loads((log_dir / "record.json").read_text())
    except (OSError, ValueError):
        record = None
    notes = []
    try:
        for line in (log_dir / "evidence.jsonl").read_text().splitlines():
            if line.strip():
                item = json.loads(line)
                if isinstance(item, dict) and item.get("kind") == "note":
                    notes.append(item)
    except (OSError, ValueError):
        notes = None
    try:
        lines = [match["text"] for match in map(LINE.match,
                 (log_dir / "upgrade-store.log").read_text().splitlines()) if match]
    except OSError:
        lines = None
    return record, notes, lines


def matches(lines, pattern):
    return [match.groupdict() for match in map(pattern.match, lines or []) if match]


def get(container, *path):
    for key in path:
        if not isinstance(container, dict) or key not in container:
            return None
        container = container[key]
    return container


def leak_summary(scan, take, lane):
    if not isinstance(scan, dict):
        return None
    label = f"{lane} leak scan"

    def mapping(value, name):
        if value is None:
            return {}
        if isinstance(value, dict):
            return value
        take.problems.append(f"{label}.{name}: not an object")
        return {}

    def total(items, key, name):
        return sum(take(item.get(key, 0), INT, f"{label}.{name}.{key}") or 0
                   for item in items.values() if isinstance(item, dict))

    families = mapping(scan.get("families"), "families")
    raw = mapping(scan.get("raw"), "raw")
    kinds = mapping(raw.get("kinds"), "raw.kinds")
    terms = mapping(scan.get("terms"), "terms")
    control_kinds = mapping(raw.get("control_kinds"), "raw.control_kinds")
    return {
        "values": total(families, "values", "families"),
        "unscanned": total(families, "unscanned", "families"),
        "control_hits": take.count(scan.get("hits"), f"{label}.hits"),
        "logs": take(scan.get("logs"), INT, f"{label}.logs"),
        "raw_files": total(kinds, "files", "raw.kinds"),
        "raw_unscanned": total(kinds, "unscanned", "raw.kinds"),
        "raw_control_hits": take.count(raw.get("hits"), f"{label}.raw.hits"),
        "sst_control": any(isinstance(found, list) and "sst" in found
                           for found in control_kinds.values()),
        "log_controls": take.count(scan.get("log_controls"), f"{label}.log_controls"),
        "term_keys": take(terms.get("keys"), INT, f"{label}.terms.keys"),
        "term_ordinary": take.count(terms.get("ordinary"), f"{label}.terms.ordinary"),
        "term_controls": take.count(terms.get("controls"), f"{label}.terms.controls"),
    }


def last_round(note):
    """The drain's last round, or an empty one when the drain's note is missing or malformed."""
    transcript = note.get("transcript") if isinstance(note, dict) else None
    if not isinstance(transcript, list) or not transcript or not isinstance(transcript[-1],
                                                                             dict):
        return {}
    return transcript[-1]


def drain(item, note, take):
    """A drain's line with its note's last round: the page's id count, the partitions it read
    directly (external review F6) and the entries those reads still found, counted."""
    lane = item["lane"]
    last = last_round(note)
    ids, left = last.get("ids"), last.get("left")
    if left is not None and not isinstance(left, list):
        take.problems.append(f"{lane} queue drain.left: not a list")
    return {"lane": lane, "rounds": int(item["rounds"]), "page_size": int(item["page"]),
            "last_page_ids": len(ids) if isinstance(ids, list) else None,
            "direct": take(last.get("direct"), INT, f"{lane} queue drain.direct"),
            "left": len(left) if isinstance(left, list) else None}


def rows(value):
    return [row for row in value if isinstance(row, dict)] if isinstance(value, list) else []


def build(log_dir, inputs):
    """The receipt of the run whose sanitized logs are in `log_dir`."""
    record, notes, lines = read_inputs(log_dir)
    record = record if isinstance(record, dict) else {}
    take = Copier()
    verdicts = matches(lines, VERDICT)
    observations = record.get("observations")
    observations = observations if isinstance(observations, dict) else {}
    seconds = {note["step"][len("lane "):]: take(note.get("seconds"), NUM,
                                                 f"{note['step']}.seconds")
               for note in notes or []
               if str(note.get("step", "")).startswith("lane ") and "seconds" in note}
    drains = {note["step"].split(":")[0]: note for note in notes or []
              if str(note.get("step", "")).endswith(": queue drain")}
    totals = {item["lane"]: int(item["total"]) for item in matches(lines, TOTAL)}
    boundaries = {(item["lane"], item["account"]) for item in matches(lines, BOUNDARY)}
    partial = matches(lines, PARTIAL)
    receipt = {
        "format": FORMAT,
        "verdict": verdicts[-1]["word"] if verdicts else "missing",
        "evidence": take(record.get("evidence"), STR, "evidence"),
        "inputs": dict(inputs),
        "binaries": {role: {key: take(get(record, role, key), STR, f"{role}.{key}")
                            for key in IDENTITY}
                     for role in ("writer", "candidate")},
        "seed": {"digest": take(record.get("seed_digest"), STR, "seed_digest"),
                 "negative_digest": take(get(record, "negative", "digest"), STR,
                                         "negative.digest"),
                 "unchanged_after": [item["lane"] for item in matches(lines, UNCHANGED)]},
        "lanes": [{"name": take(lane, STR, "lanes"), "seconds": seconds.get(lane)}
                  for lane in (record.get("lanes") if isinstance(record.get("lanes"), list)
                               else [])],
        "accounts": {
            "fixture": len(record.get("accounts") or {}),
            "fixture_key": sum(1 for item in (record.get("accounts") or {}).values()
                               if isinstance(item, dict) and item.get("key") is True),
            "base": len(get(record, "base", "accounts") or []),
            "vacation": len(get(record, "vacation", "accounts") or {}),
            "negative": len(get(record, "negative", "accounts") or {}),
        },
        "ids": {
            "o1_expected": {"email": take(get(record, "o1", "needle"), STR, "o1.needle"),
                            "uid": take(get(record, "o1", "needle_uid"), INT, "o1.needle_uid"),
                            "decoy": take(get(record, "o1", "decoy"), STR, "o1.decoy")},
            "o1_actual": [{"lane": item["lane"], "email": item["email"],
                           "uid": int(item["uid"])} for item in matches(lines, CONTROL)],
            "keys_expected": {key: take(get(record, "keys", key, "needle"), STR,
                                        f"keys.{key}.needle") for key in WRITER_KEYS},
            "keys_under_writer": [{"account": item["account"], "email": item["email"],
                                   "unavailable": int(item["n"])}
                                  for item in matches(lines, WRITER_SERVED)],
        },
        "queue": [{**drain(item, drains.get(item["lane"]), take),
                   "total": totals.get(item["lane"])} for item in matches(lines, DRAINED)],
        "epoch": [{"lane": item["lane"], "account": item["account"],
                   "unavailable": int(item["n"]),
                   "one_boundary": (item["lane"], item["account"]) in boundaries}
                  for item in matches(lines, EPOCH)],
        "rollback": {"restored_digest": (matches(lines, RESTORED) or [{}])[-1].get("digest"),
                     "old_reads_matched": bool(matches(lines, ROLLBACK_READ)),
                     "recorded_views": sorted(view for view in
                                              (get(record, "vacation", "rollback") or {})
                                              if isinstance(view, str))},
        "remedy": {"version_1_again": bool(matches(lines, REMEDY_V1))},
        "destroying": {
            "marker_links": int((matches(lines, MARKER) or [{"links": -1}])[-1]["links"]),
            "cleared_links": int((matches(lines, CLEARED) or [{"links": -1}])[-1]["links"])},
        "concurrent_delivery": {
            key: take(get(observations, "untouched-v1 concurrent delivery", key), kinds,
                      f"untouched-v1 concurrent delivery.{key}")
            for key, kinds in (("answers", INT), ("unavailable", INT),
                               ("unavailable_after", INT), ("overlap", BOOL))},
        "matrix": {"rows_passed": int((matches(lines, MATRIX_PASSED) or [{"rows": -1}])[-1]
                                      ["rows"]),
                   "cases": [{"case": take(row.get("case"), STR, "matrix.case"),
                              "evidence": take(row.get("evidence"), STR, "matrix.evidence"),
                              # The other fields are free text; only their presence is copied.
                              "complete": all(isinstance(row.get(key), str) and row[key]
                                              for key in MATRIX_FIELDS)}
                             for row in rows(observations.get("matrix"))]},
        "leak_scans": {lane: leak_summary(observations.get(f"{lane} leak scan"), take, lane)
                       for lane in LEAK_LANES},
        "vacation": {
            "replies": [{key: take(row.get(key), kinds, f"vacation replies.{key}")
                         for key, kinds in REPLY_FIELDS}
                        for row in rows(observations.get("vacation replies"))],
            "reply_rows": take.count(observations.get("vacation replies"),
                                     "vacation replies"),
            "interrupted_apply": [{key: take(row.get(key), kinds,
                                             f"vacation interrupted apply.{key}")
                                   for key, kinds in PROBE_FIELDS}
                                  for row in rows(observations.get("vacation interrupted "
                                                                   "apply"))],
            "probe_rows": take.count(observations.get("vacation interrupted apply"),
                                     "vacation interrupted apply"),
            "partial_stop_observed": partial[-1]["seen"] == "yes" if partial else None,
            "probes_logged": int(partial[-1]["probes"]) if partial else None,
        },
    }
    missing = [name for name, value in (("record.json", record or None),
                                        ("evidence.jsonl", notes),
                                        ("upgrade-store.log", lines)) if value is None]
    receipt["problems"] = ([f"missing {name}" for name in missing] + take.problems
                           + problems(receipt))
    return receipt


def problems(receipt):
    """Every missing or contradicting piece of evidence, as fixed text with lane names."""
    found = []

    def need(condition, text):
        if not condition:
            found.append(text)

    need(receipt["verdict"] == "PASSED", f"the run's verdict is {receipt['verdict']}")
    outcome = receipt["inputs"].get("harness_outcome")
    need(outcome in ("success", "0"), "the harness step did not succeed (its outcome is "
         f"{outcome if isinstance(outcome, str) and OUTCOME.fullmatch(outcome) else 'missing'})")
    run = receipt["inputs"].get("candidate_run")
    need(isinstance(run, str) and RUN.fullmatch(run), "the producing run is missing")
    need(receipt["evidence"] == "pinned-digest", "the run's evidence class is not pinned-digest")
    inputs = receipt["inputs"]
    for role, (source_key, digest_key) in ROLE_INPUTS.items():
        binary = receipt["binaries"][role]
        for field, key, label, pattern in (("source", source_key, "source", COMMIT),
                                           ("sha256", digest_key, "digest", HEX)):
            expected = inputs.get(key)
            if not (isinstance(expected, str) and pattern.fullmatch(expected)):
                need(False, f"the {role}'s expected {label} was not given")
            else:
                need(binary[field] == expected, f"the {role}'s {label} is not the expected one")
        need(binary["state"] == "clean", f"the {role} is not clean")
        for key, value in EXPECTED[role].items():
            need(binary[key] == value, f"the {role}'s {key} is not {value}")
    need(inputs.get("writer_source") == WRITER_SOURCE,
         "the writer's expected source is not the published writer's")
    archive = inputs.get("writer_archive_sha256")
    if not (isinstance(archive, str) and HEX.fullmatch(archive)):
        need(False, "the writer archive's digest was not given")
    else:
        need(archive == WRITER_ARCHIVE_SHA256,
             "the writer archive's digest is not the published archive's")
    need(isinstance(receipt["seed"]["digest"], str)
         and HEX.fullmatch(receipt["seed"]["digest"]), "the seed digest is missing")
    need(isinstance(receipt["seed"]["negative_digest"], str)
         and HEX.fullmatch(receipt["seed"]["negative_digest"]),
         "the negative seed digest is missing")
    names = [lane["name"] for lane in receipt["lanes"]]
    need(names == list(LANES), "the run did not hold every lane in order")
    for lane in receipt["lanes"]:
        need(isinstance(lane["seconds"], (int, float)), f"lane {lane['name']}: no duration")
    need(receipt["seed"]["unchanged_after"] == list(LANES),
         "the seed was not found unchanged after every lane")
    accounts = receipt["accounts"]
    need(accounts["fixture"] == 4 and accounts["fixture_key"] == 3,
         "the search fixture does not hold O1 and three key accounts")
    need(accounts["base"] >= 3 and accounts["vacation"] >= 5 and accounts["negative"] >= 5,
         "a seed fixture is missing accounts")
    ids = receipt["ids"]
    expected = ids["o1_expected"]
    need(isinstance(expected["email"], str) and type(expected["uid"]) is int,
         "O1's expected ids are missing")
    actual = {item["lane"]: item for item in ids["o1_actual"]}
    for lane in CONTROL_LANES:
        item = actual.get(lane)
        need(item is not None and item["email"] == expected["email"]
             and item["uid"] == expected["uid"],
             f"lane {lane}: O1's positive control is missing or another id")
    writer = {item["account"]: item for item in ids["keys_under_writer"]}
    for key in WRITER_KEYS:
        need(key in writer and writer[key]["email"] == ids["keys_expected"].get(key),
             f"{key}: the writer's served id is missing or not the recorded one")
    queue = {item["lane"]: item for item in receipt["queue"]}
    for lane in DRAIN_LANES:
        item = queue.get(lane)
        need(item is not None and item["total"] == 0 and item["last_page_ids"] == 0,
             f"lane {lane}: the index queue drain or its zero total is missing")
        need(item is not None and type(item["direct"]) is int and item["direct"] > 0
             and item["left"] == 0,
             f"lane {lane}: the drain's direct partition reads are missing or found work")
    epochs = {(item["lane"], item["account"]): item for item in receipt["epoch"]}
    for lane, keys in EPOCH_LANES.items():
        for key in keys:
            need((lane, key) in epochs, f"lane {lane}: {key}'s change boundary is missing")
    for lane, keys in BOUNDARIES.items():
        for key in keys:
            need((lane, key) in epochs and epochs[(lane, key)]["one_boundary"],
                 f"lane {lane}: {key} has no single boundary across the restart")
    rollback = receipt["rollback"]
    need(rollback["restored_digest"] == receipt["seed"]["digest"],
         "the rollback did not restore the sealed seed")
    need(rollback["old_reads_matched"], "the rollback's old-binary readback is missing")
    need(len(rollback["recorded_views"]) >= 5, "the rollback's recorded views are missing")
    need(receipt["remedy"]["version_1_again"], "the remedy's version 1 manifest is missing")
    destroying = receipt["destroying"]
    need(destroying["marker_links"] > 0 and destroying["cleared_links"]
         == destroying["marker_links"], "the version 1 destroying marker's lane is missing")
    concurrent = receipt["concurrent_delivery"]
    need(all(type(concurrent[key]) is int for key in ("answers", "unavailable",
                                                      "unavailable_after"))
         and type(concurrent["overlap"]) is bool and concurrent["answers"] >= 2,
         "the concurrent delivery's answers are missing")
    matrix = receipt["matrix"]
    need(matrix["rows_passed"] > 0 and matrix["rows_passed"] == len(matrix["cases"]),
         "the control matrix's rows are missing")
    for number, case in enumerate(matrix["cases"], 1):
        need(isinstance(case["case"], str) and case["case"]
             and isinstance(case["evidence"], str) and case["evidence"] and case["complete"],
             f"the control matrix's row {number} is incomplete")
    for lane, scan in receipt["leak_scans"].items():
        need(isinstance(scan, dict) and scan["values"] > 0 and scan["unscanned"] == 0
             and scan["control_hits"] > 0 and scan["raw_files"] > 0
             and scan["raw_unscanned"] == 0 and scan["raw_control_hits"] > 0
             and scan["log_controls"] > 0 and type(scan["term_keys"]) is int
             and scan["term_ordinary"] > 0 and scan["term_controls"] > 0
             and (lane != "production" or scan["sst_control"]),
             f"lane {lane}: the leak scan or raw pass is missing or incomplete")
    vacation = receipt["vacation"]
    replies = vacation["replies"]
    need(bool(replies) and len(replies) == vacation["reply_rows"],
         "the vacation reply counts are missing")
    for number, row in enumerate(replies, 1):
        need(all(row[key] is not None for key, _ in REPLY_FIELDS),
             f"the vacation reply row {number} is incomplete")
    phases = {row["phase"] for row in replies}
    need(phases == PHASES, "the vacation reply phases are not exactly "
         + ", ".join(sorted(PHASES)))
    planned = sorted(((row["phase"], row["responder"], row["sender"]) for row in replies),
                     key=repr)
    need(planned == sorted(REPLY_PLAN, key=repr),
         "the vacation reply rows are not the harness's plan")
    probes = vacation["interrupted_apply"]
    need(bool(probes) and len(probes) == vacation["probe_rows"],
         "the interrupted apply's probes are missing")
    for number, probe in enumerate(probes, 1):
        need(all(probe[key] is not None for key, _ in PROBE_FIELDS)
             and probe["outcome"] in OUTCOMES and probe["probe"] == number,
             f"the interrupted apply's probe {number} is incomplete")
    seen = vacation["partial_stop_observed"]
    need(seen is not None, "the interrupted apply's partial-stop line is missing")
    need(vacation["probes_logged"] == len(probes),
         "the interrupted apply's logged probe count is not the recorded one")
    need(seen is None or seen == any(probe["outcome"] == "partial" for probe in probes),
         "the interrupted apply's partial-stop line contradicts its probes")
    found.extend(unsafe(receipt))
    return found


def refusal(value, key):
    """Why a string may not be copied, or None."""
    if key in DIGEST_KEYS:
        if not any(pattern.fullmatch(value) for pattern in DIGEST_KEYS[key]):
            return "not a digest or commit"
        return None
    if not SAFE.fullmatch(value):
        return "a value outside the receipt's alphabet"
    if CREDENTIAL.search(value):
        return "credential-shaped text"
    return None


def unsafe(value, where="receipt", key=None):
    """Strings that may not be copied out: outside the alphabet, credential-shaped, or a digest
    field that is not one."""
    if isinstance(value, dict):
        return [problem for name, item in value.items()
                for problem in unsafe(name, where) + unsafe(item, f"{where}.{name}", name)]
    if isinstance(value, list):
        return [problem for item in value for problem in unsafe(item, where, key)]
    if isinstance(value, str):
        reason = refusal(value, key)
        if reason:
            return [f"{where}: {reason}"]
    return []


def scrub(value, key=None):
    """The receipt with every value that may not be copied replaced."""
    if isinstance(value, dict):
        return {name: scrub(item, name) for name, item in value.items()
                if isinstance(name, str) and refusal(name, None) is None}
    if isinstance(value, list):
        return [scrub(item, key) for item in value]
    if isinstance(value, str) and refusal(value, key):
        return "[refused]"
    return value


def checked(value, pattern, name):
    if value is not None and not pattern.fullmatch(value):
        raise argparse.ArgumentTypeError(f"{name} is malformed")
    return value


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--log-dir", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--old-sha256", required=True)
    parser.add_argument("--writer-source", required=True)
    parser.add_argument("--candidate-sha256", required=True)
    parser.add_argument("--candidate-source", required=True)
    parser.add_argument("--candidate-run")
    parser.add_argument("--harness-outcome")
    parser.add_argument("--writer-archive-sha256", required=True)
    args = parser.parse_args(argv)
    try:
        inputs = {
            "old_sha256": checked(args.old_sha256, HEX, "--old-sha256"),
            "writer_source": checked(args.writer_source, COMMIT, "--writer-source"),
            "candidate_sha256": checked(args.candidate_sha256, HEX, "--candidate-sha256"),
            "candidate_source": checked(args.candidate_source, COMMIT, "--candidate-source"),
            "candidate_run": checked(args.candidate_run, RUN, "--candidate-run"),
            "writer_archive_sha256": checked(args.writer_archive_sha256, HEX,
                                             "--writer-archive-sha256"),
            "harness_outcome": checked(args.harness_outcome, OUTCOME, "--harness-outcome"),
        }
    except argparse.ArgumentTypeError as error:
        parser.error(str(error))
    receipt = scrub(build(args.log_dir, inputs))
    descriptor = os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
    with os.fdopen(descriptor, "w") as output:
        output.write(json.dumps(receipt, indent=1, sort_keys=True) + "\n")
    for problem in receipt["problems"]:
        print("upgrade receipt: " + problem, file=sys.stderr)
    print(f"upgrade receipt: verdict {receipt['verdict']}, {len(receipt['problems'])} problem(s)")
    return 1 if receipt["problems"] else 0


if __name__ == "__main__":
    sys.exit(main())
