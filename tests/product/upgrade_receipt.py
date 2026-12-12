#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""The two-binary upgrade run's receipt: the whitelisted summary CI keeps.

Run after `upgrade_store.py` with
    python3 -I tests/product/upgrade_receipt.py --log-dir DIR --output FILE \\
        --old-sha256 OLD --candidate-sha256 NEW --candidate-source SHA \\
        [--candidate-run RUN] [--writer-archive-sha256 ARCHIVE]

It reads the harness's sanitized `record.json`, `evidence.jsonl` and `upgrade-store.log` from
DIR and writes only counts, synthetic ids, sources and digests, queue and epoch results,
vacation counts and rollback results, each taken from a fixed field or a fixed harness line.
Nothing else is copied: no password, grant, key, address, raw authentication, message or event
content, configuration or store image, and no free text but fixed labels. It writes the receipt
even for a failed run, and exits 1 when the run did not pass, when the pinned digests or source
differ, or when any expected piece of evidence is missing (fail closed). Standard library only.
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

# Every string a receipt may carry: ids, digests, versions and fixed labels.
SAFE = re.compile(r"^[A-Za-z0-9 _.,:;()'/=+-]{0,120}$")
HEX = re.compile(r"^[0-9a-f]{64}$")
COMMIT = re.compile(r"^[0-9a-f]{40}$")
RUN = re.compile(r"^[0-9]{1,20}(/[0-9]{1,5})?$")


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


def leak_summary(scan):
    if not isinstance(scan, dict):
        return None
    families = scan.get("families") or {}
    raw = scan.get("raw") or {}
    kinds = raw.get("kinds") or {}
    terms = scan.get("terms") or {}
    return {
        "values": sum(int(item.get("values", 0)) for item in families.values()),
        "unscanned": sum(int(item.get("unscanned", 0)) for item in families.values()),
        "control_hits": len(scan.get("hits") or {}),
        "logs": scan.get("logs"),
        "raw_files": sum(int(item.get("files", 0)) for item in kinds.values()),
        "raw_unscanned": sum(int(item.get("unscanned", 0)) for item in kinds.values()),
        "raw_control_hits": len(raw.get("hits") or {}),
        "sst_control": any("sst" in (found or []) for found in
                           (raw.get("control_kinds") or {}).values()),
        "log_controls": len(scan.get("log_controls") or {}),
        "term_keys": terms.get("keys"),
        "term_ordinary": len(terms.get("ordinary") or {}),
        "term_controls": len(terms.get("controls") or {}),
    }


def build(log_dir, inputs):
    """The receipt of the run whose sanitized logs are in `log_dir`."""
    record, notes, lines = read_inputs(log_dir)
    record = record if isinstance(record, dict) else {}
    verdicts = matches(lines, VERDICT)
    observations = record.get("observations") or {}
    seconds = {note["step"][len("lane "):]: note.get("seconds") for note in notes or []
               if str(note.get("step", "")).startswith("lane ") and "seconds" in note}
    drains = {note["step"].split(":")[0]: note for note in notes or []
              if str(note.get("step", "")).endswith(": queue drain")}
    totals = {item["lane"]: int(item["total"]) for item in matches(lines, TOTAL)}
    boundaries = {(item["lane"], item["account"]) for item in matches(lines, BOUNDARY)}
    partial = matches(lines, PARTIAL)
    receipt = {
        "format": FORMAT,
        "verdict": verdicts[-1]["word"] if verdicts else "missing",
        "evidence": record.get("evidence"),
        "inputs": dict(inputs),
        "binaries": {role: {key: get(record, role, key) for key in IDENTITY}
                     for role in ("writer", "candidate")},
        "seed": {"digest": record.get("seed_digest"),
                 "negative_digest": get(record, "negative", "digest"),
                 "unchanged_after": [item["lane"] for item in matches(lines, UNCHANGED)]},
        "lanes": [{"name": lane, "seconds": seconds.get(lane)} for lane in
                  record.get("lanes") or []],
        "accounts": {
            "fixture": len(record.get("accounts") or {}),
            "fixture_key": sum(1 for item in (record.get("accounts") or {}).values()
                               if isinstance(item, dict) and item.get("key") is True),
            "base": len(get(record, "base", "accounts") or []),
            "vacation": len(get(record, "vacation", "accounts") or {}),
            "negative": len(get(record, "negative", "accounts") or {}),
        },
        "ids": {
            "o1_expected": {"email": get(record, "o1", "needle"),
                            "uid": get(record, "o1", "needle_uid"),
                            "decoy": get(record, "o1", "decoy")},
            "o1_actual": [{"lane": item["lane"], "email": item["email"],
                           "uid": int(item["uid"])} for item in matches(lines, CONTROL)],
            "keys_expected": {key: get(record, "keys", key, "needle") for key in WRITER_KEYS},
            "keys_under_writer": [{"account": item["account"], "email": item["email"],
                                   "unavailable": int(item["n"])}
                                  for item in matches(lines, WRITER_SERVED)],
        },
        "queue": [{"lane": item["lane"], "rounds": int(item["rounds"]),
                   "page_size": int(item["page"]),
                   "last_page_ids": len((get(drains, item["lane"], "transcript") or [{}])[-1]
                                        .get("ids") or []),
                   "total": totals.get(item["lane"])} for item in matches(lines, DRAINED)],
        "epoch": [{"lane": item["lane"], "account": item["account"],
                   "unavailable": int(item["n"]),
                   "one_boundary": (item["lane"], item["account"]) in boundaries}
                  for item in matches(lines, EPOCH)],
        "rollback": {"restored_digest": (matches(lines, RESTORED) or [{}])[-1].get("digest"),
                     "old_reads_matched": bool(matches(lines, ROLLBACK_READ)),
                     "recorded_views": sorted((get(record, "vacation", "rollback") or {}))},
        "remedy": {"version_1_again": bool(matches(lines, REMEDY_V1))},
        "destroying": {
            "marker_links": int((matches(lines, MARKER) or [{"links": -1}])[-1]["links"]),
            "cleared_links": int((matches(lines, CLEARED) or [{"links": -1}])[-1]["links"])},
        "concurrent_delivery": {
            key: get(observations, "untouched-v1 concurrent delivery", key)
            for key in ("answers", "unavailable", "unavailable_after")},
        "matrix": {"rows_passed": int((matches(lines, MATRIX_PASSED) or [{"rows": -1}])[-1]
                                      ["rows"]),
                   "cases": [{"case": row.get("case"), "evidence": row.get("evidence")}
                             for row in observations.get("matrix") or []
                             if isinstance(row, dict)]},
        "leak_scans": {lane: leak_summary(observations.get(f"{lane} leak scan"))
                       for lane in LEAK_LANES},
        "vacation": {
            "replies": [{key: row.get(key) for key in ("phase", "responder", "sender",
                                                       "enabled", "deliveries", "replies")}
                        for row in observations.get("vacation replies") or []
                        if isinstance(row, dict)],
            "interrupted_apply": [{key: row.get(key) for key in ("probe", "outcome",
                                                                 "remaining")}
                                  for row in observations.get("vacation interrupted apply")
                                  or [] if isinstance(row, dict)],
            "partial_stop_observed": partial[-1]["seen"] == "yes" if partial else None,
        },
    }
    missing = [name for name, value in (("record.json", record or None),
                                        ("evidence.jsonl", notes),
                                        ("upgrade-store.log", lines)) if value is None]
    receipt["problems"] = [f"missing {name}" for name in missing] + problems(receipt)
    return receipt


def problems(receipt):
    """Every missing or contradicting piece of evidence, as fixed text with lane names."""
    found = []

    def need(condition, text):
        if not condition:
            found.append(text)

    need(receipt["verdict"] == "PASSED", f"the run's verdict is {receipt['verdict']}")
    need(receipt["evidence"] == "pinned-digest", "the run's evidence class is not pinned-digest")
    inputs = receipt["inputs"]
    for role, key in (("writer", "old_sha256"), ("candidate", "candidate_sha256")):
        need(receipt["binaries"][role]["sha256"] == inputs.get(key),
             f"the {role}'s digest is not the expected one")
        need(receipt["binaries"][role]["state"] == "clean", f"the {role} is not clean")
    need(receipt["binaries"]["candidate"]["source"] == inputs.get("candidate_source"),
         "the candidate's source is not the expected one")
    need(isinstance(receipt["seed"]["digest"], str) and HEX.match(receipt["seed"]["digest"]),
         "the seed digest is missing")
    need(isinstance(receipt["seed"]["negative_digest"], str)
         and HEX.match(receipt["seed"]["negative_digest"]), "the negative seed digest is missing")
    names = [lane["name"] for lane in receipt["lanes"]]
    need(names == list(LANES), "the run did not hold every lane in order")
    for lane in receipt["lanes"]:
        need(isinstance(lane["seconds"], (int, float)), f"lane {lane['name']}: no duration")
    need(receipt["seed"]["unchanged_after"] == list(LANES),
         "the seed was not found unchanged after every lane")
    accounts = receipt["accounts"]
    need(accounts["fixture"] == 4 and accounts["fixture_key"] == 3,
         "the search fixture does not hold O1 and three key accounts")
    need(accounts["base"] >= 3 and accounts["vacation"] >= 5 and accounts["negative"] >= 4,
         "a seed fixture is missing accounts")
    ids = receipt["ids"]
    expected = ids["o1_expected"]
    need(isinstance(expected["email"], str) and isinstance(expected["uid"], int),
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
    need(all(isinstance(concurrent[key], int) for key in concurrent)
         and concurrent["answers"] >= 2 and concurrent["unavailable"] >= 1,
         "the concurrent delivery's answers are missing")
    matrix = receipt["matrix"]
    need(matrix["rows_passed"] > 0 and matrix["rows_passed"] == len(matrix["cases"]),
         "the control matrix's rows are missing")
    for lane, scan in receipt["leak_scans"].items():
        need(isinstance(scan, dict) and scan["values"] > 0 and scan["unscanned"] == 0
             and scan["control_hits"] > 0 and scan["raw_files"] > 0
             and scan["raw_unscanned"] == 0 and scan["raw_control_hits"] > 0
             and scan["log_controls"] > 0 and isinstance(scan["term_keys"], int)
             and scan["term_ordinary"] > 0 and scan["term_controls"] > 0
             and (lane != "production" or scan["sst_control"]),
             f"lane {lane}: the leak scan or raw pass is missing or incomplete")
    phases = {row["phase"] for row in receipt["vacation"]["replies"]}
    need({"writer"} < phases and len(phases) >= 3, "the vacation reply counts are missing")
    need(bool(receipt["vacation"]["interrupted_apply"]),
         "the interrupted apply's probes are missing")
    need(receipt["vacation"]["partial_stop_observed"] is not None,
         "the interrupted apply's partial-stop line is missing")
    found.extend(unsafe(receipt))
    return found


def unsafe(value, where="receipt"):
    """Strings outside the whitelist's alphabet (never copied out)."""
    if isinstance(value, dict):
        return [problem for key, item in value.items()
                for problem in unsafe(key, where) + unsafe(item, f"{where}.{key}")]
    if isinstance(value, list):
        return [problem for item in value for problem in unsafe(item, where)]
    if isinstance(value, str) and not SAFE.match(value):
        return [f"{where}: a value outside the receipt's alphabet"]
    return []


def scrub(value):
    """The receipt with every value outside the alphabet replaced."""
    if isinstance(value, dict):
        return {key: scrub(item) for key, item in value.items() if isinstance(key, str)
                and SAFE.match(key)}
    if isinstance(value, list):
        return [scrub(item) for item in value]
    if isinstance(value, str) and not SAFE.match(value):
        return "[refused]"
    return value


def checked(value, pattern, name):
    if value is not None and not pattern.match(value):
        raise argparse.ArgumentTypeError(f"{name} is malformed")
    return value


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--log-dir", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--old-sha256", required=True)
    parser.add_argument("--candidate-sha256", required=True)
    parser.add_argument("--candidate-source", required=True)
    parser.add_argument("--candidate-run")
    parser.add_argument("--writer-archive-sha256")
    args = parser.parse_args(argv)
    try:
        inputs = {
            "old_sha256": checked(args.old_sha256, HEX, "--old-sha256"),
            "candidate_sha256": checked(args.candidate_sha256, HEX, "--candidate-sha256"),
            "candidate_source": checked(args.candidate_source, COMMIT, "--candidate-source"),
            "candidate_run": checked(args.candidate_run, RUN, "--candidate-run"),
            "writer_archive_sha256": checked(args.writer_archive_sha256, HEX,
                                             "--writer-archive-sha256"),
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
