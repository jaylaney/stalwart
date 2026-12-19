# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""Failure controls of the two-binary upgrade harness, with the standard library only.

Run with `python3 -B -m unittest discover -s tests/product -p test_upgrade_store.py -v`.

The registry checkers (the reindex task waiter, the index queue pager and the final total
check) are driven through a scripted fake transport and must end in a gate failure within a
bounded number of calls (Task 6's "Failure controls: Python unit tests"). The infrastructure
controls (identities, digests, state roots, lane copies, flags, process stop, fixtures,
queue work and the offline inspector's output) run against temporary directories and
stand-in server executables.
"""
import contextlib
import datetime
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from unittest.mock import patch

import upgrade_matrix
import upgrade_store
import upgrade_vacation
from upgrade_store import GateError, HarnessError

NOW = datetime.datetime(2026, 12, 12, 8, 0, 0, tzinfo=datetime.timezone.utc)
WRITER_LINE = ("Stalwart Server fork v0.4.0-beta.1 (upstream v1.0.3 "
               "8b32686532d34623e9ce8e1237cf2bed9554af38; source "
               "adb417777a40658ef54acaf06b527dce8c6f8682; clean)")
CANDIDATE_LINE = ("Stalwart Server fork v0.5.0-beta.1 (upstream v1.2.3 "
                  "a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e; source "
                  "26a27edc375b7550cbc9ab0c045865572e83c494; clean)")


class Script:
    """A fake registry transport: a handler per call, and a hard bound on the call count."""

    def __init__(self, handler, limit=200):
        self.handler = handler
        self.limit = limit
        self.calls = []

    def __call__(self, method, arguments):
        self.calls.append((method, json.loads(json.dumps(arguments))))
        if len(self.calls) > self.limit:
            raise AssertionError("the checker did not stop within the call bound")
        return self.handler(method, arguments, len(self.calls))


class Clock:
    def __init__(self, start=0.0):
        self.now = start

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


def partition(number, failed=False, updates=0, deletions=0, index=1):
    status = ({"@type": "Failed", "failedAt": "2026-12-12T08:00:00Z", "reason": "x",
               "nextRetry": "2026-12-12T09:00:00Z"} if failed else {"@type": "Running"})
    return {"id": f"p{number}", "index": "email", "partition": number,
            "queuedUpdates": updates, "queuedDeletions": deletions, "status": status}


def queue(pages_by_round, statuses_by_round, round_of=None):
    """A queue script: per round, the sorted partition ids and their status objects.

    A round starts at each query at position 0.
    """
    state = {"round": -1}

    def handler(method, arguments, count):
        if method == "x:IndexQueueStatus/query":
            if arguments.get("calculateTotal"):
                return "x:IndexQueueStatus/query", {"ids": [], "total": 0}
            position = arguments.get("position", 0)
            if position == 0:
                state["round"] += 1
            index = min(state["round"], len(pages_by_round) - 1)
            ids = pages_by_round[index]
            limit = arguments["limit"]
            return "x:IndexQueueStatus/query", {"ids": ids[position:position + limit]}
        if method == "x:IndexQueueStatus/get":
            index = min(state["round"], len(statuses_by_round) - 1)
            statuses = statuses_by_round[index]
            found = [statuses[i] for i in arguments["ids"] if i in statuses]
            missing = [i for i in arguments["ids"] if i not in statuses]
            return "x:IndexQueueStatus/get", {"list": found, "notFound": missing}
        raise AssertionError(method)
    return handler


def page_one_only(call, page_size):
    """The test's own mutation: a checker that reads only the first page and accepts a page
    with no failed partition and no queued counts."""
    _, result = call("x:IndexQueueStatus/query", {"filter": {"index": "email"},
                                                  "sort": [{"property": "id"}],
                                                  "position": 0, "limit": page_size})
    ids = result["ids"]
    if not ids:
        return True
    _, got = call("x:IndexQueueStatus/get", {"ids": ids})
    return not any(entry["status"]["@type"] == "Failed" or entry["queuedUpdates"]
                   or entry["queuedDeletions"] for entry in got["list"])


class QueuePagerTests(unittest.TestCase):
    def drain(self, script, page_size=1, rounds=50, seconds=600, partitions=("p1",)):
        clock = Clock()
        return upgrade_store.drain_index_queue(script, list(partitions), page_size, rounds,
                                               seconds, sleep=clock.sleep, clock=clock)

    def test_failed_partition_beyond_page_one(self):
        statuses = {"p1": partition(1), "p2": partition(2, failed=True)}
        handler = queue([["p1", "p2"]], [statuses])
        with self.assertRaises(GateError) as caught:
            self.drain(Script(handler, limit=20))
        self.assertIn("p2", str(caught.exception))
        self.assertIn("account 2", str(caught.exception))
        # The control: a checker that reads only page one passes this script wrongly.
        self.assertTrue(page_one_only(Script(queue([["p1", "p2"]], [statuses])), 1))

    def test_persistently_failed_partition_stops_at_the_first_round(self):
        script = Script(queue([["p7"]], [{"p7": partition(7, failed=True)}]), limit=20)
        with self.assertRaises(GateError):
            self.drain(script)
        queries = [call for call in script.calls if call[0] == "x:IndexQueueStatus/query"
                   and call[1].get("position") == 0]
        self.assertEqual(len(queries), 1)

    def test_changing_pages_restart_then_pass_once_drained(self):
        pages = [["p1", "p2"], ["p1", "p3"], ["p3"], []]
        statuses = [{"p1": partition(1, updates=4), "p2": partition(2, deletions=1)},
                    {"p1": partition(1, updates=1)},          # p3 answers notFound
                    {"p3": partition(3)},
                    {}]
        result = self.drain(Script(queue(pages, statuses), limit=60), page_size=2)
        self.assertGreaterEqual(result["rounds"], 4)

    def test_a_queue_that_never_drains_fails_at_the_bound(self):
        script = Script(queue([["p1"]], [{"p1": partition(1, updates=3)}]), limit=400)
        with self.assertRaises(GateError) as caught:
            self.drain(script, rounds=5)
        self.assertIn("p1", str(caught.exception))
        with self.assertRaises(GateError):
            self.drain(Script(queue([["p1"]], [{"p1": partition(1, updates=3)}]), limit=4000),
                       rounds=10000, seconds=30)

    def test_summed_counts_at_the_budget_split_the_batch(self):
        statuses = {"p1": partition(1, updates=6000), "p2": partition(2, updates=4000)}

        def handler(method, arguments, count):
            ids = arguments["ids"]
            found = [dict(statuses[i]) for i in ids]
            if len(ids) > 1:
                # The server's one budget per request caps the later partition.
                found[1]["queuedUpdates"] = 10000 - found[0]["queuedUpdates"]
            return "x:IndexQueueStatus/get", {"list": found, "notFound": []}
        script = Script(handler)
        counts = upgrade_store.queue_counts(script, ["p1", "p2"], 2)
        self.assertEqual({entry["id"]: entry["queuedUpdates"] for entry in counts["list"]},
                         {"p1": 6000, "p2": 4000})
        self.assertGreaterEqual(len(script.calls), 3)

    def test_a_count_that_cannot_be_made_exact_is_refused(self):
        script = Script(lambda method, arguments, count: (
            "x:IndexQueueStatus/get",
            {"list": [partition(1, updates=10000)], "notFound": []}), limit=10)
        with self.assertRaises(GateError):
            upgrade_store.queue_counts(script, ["p1"], 2)

    # External review F6: the listing reads only control keys, which a worker's flush can clear
    # while a later batch of the same partition is still queued. After an empty listing every
    # reindexed account's partition is read directly, one id per request.
    def test_an_empty_listing_with_a_queued_partition_does_not_finish(self):
        pages = [[], [], []]
        statuses = [{"p2": partition(2, updates=3)}, {"p2": partition(2, updates=1)}, {}]
        script = Script(queue(pages, statuses), limit=60)
        result = self.drain(script, partitions=("p1", "p2"))
        self.assertEqual(result["rounds"], 3)
        self.assertEqual([entry.get("left") for entry in result["transcript"]],
                         [[{"id": "p2", "partition": 2, "queuedUpdates": 3,
                            "queuedDeletions": 0, "status": "Running"}],
                          [{"id": "p2", "partition": 2, "queuedUpdates": 1,
                            "queuedDeletions": 0, "status": "Running"}], []])
        gets = [call[1]["ids"] for call in script.calls if call[0] == "x:IndexQueueStatus/get"]
        self.assertEqual(gets, [["p1"], ["p2"]] * 3)
        self.assertEqual(result["transcript"][-1]["ids"], [])
        # The control: the drain before this fix returned at the first empty listing.
        self.assertEqual(script.calls[0][0], "x:IndexQueueStatus/query")

    def test_a_partition_queued_under_an_empty_listing_fails_at_the_bound(self):
        script = Script(queue([[]], [{"p1": partition(1, deletions=2)}]), limit=400)
        with self.assertRaises(GateError) as caught:
            self.drain(script, rounds=5)
        self.assertIn("direct reads found", str(caught.exception))
        self.assertIn("p1", str(caught.exception))

    def test_a_failed_partition_under_an_empty_listing_fails(self):
        script = Script(queue([[]], [{"p1": partition(1, failed=True)}]), limit=20)
        with self.assertRaises(GateError) as caught:
            self.drain(script)
        self.assertIn("p1", str(caught.exception))

    def test_a_direct_read_must_answer_its_id_alone(self):
        for reply in ({"list": [], "notFound": []},
                      {"list": [partition(1)], "notFound": ["p1"]},
                      {"list": [], "notFound": ["p9"]},
                      {"list": [partition(9)], "notFound": []}):
            def handler(method, arguments, count, reply=reply):
                if method == "x:IndexQueueStatus/query":
                    return method, {"ids": []}
                return method, reply
            with self.subTest(reply=reply), self.assertRaises(GateError):
                self.drain(Script(handler, limit=10))
        with self.assertRaises(GateError):
            self.drain(Script(queue([[]], [{}]), limit=10), partitions=())

    def test_partition_ids_are_the_accounts_ids(self):
        # QueuePartition::to_id with the Email index's code 0: the account id's own text.
        for number in (0, 1, 4, 31, 32, 1023, 1 << 31, (1 << 32) - 1):
            with self.subTest(number=number):
                text = upgrade_store.email_partition(number)
                self.assertEqual(upgrade_store.decode_id(text), number)
        self.assertEqual(upgrade_store.email_partition(4), "e")
        self.assertEqual(upgrade_store.email_partition(32), "ba")
        for bad in (-1, 1 << 32, "4", None):
            with self.subTest(bad=bad), self.assertRaises(GateError):
                upgrade_store.email_partition(bad)

    def test_method_errors_fail(self):
        for kind in ("unsupportedSort", "invalidArguments"):
            script = Script(lambda method, arguments, count, kind=kind: (
                "error", {"type": kind}), limit=5)
            with self.assertRaises(GateError) as caught:
                self.drain(script)
            self.assertIn(kind, str(caught.exception))

    def test_malformed_query_pages_fail(self):
        for reply in ({}, {"ids": None}, {"ids": [3]}):
            script = Script(lambda method, arguments, count, reply=reply: (
                "x:IndexQueueStatus/query", reply), limit=5)
            with self.assertRaises(GateError):
                self.drain(script)


class FinalTotalTests(unittest.TestCase):
    def check(self, reply, name="x:IndexQueueStatus/query", direct=None):
        direct = direct or {}

        def handler(method, arguments, count):
            if method == "x:IndexQueueStatus/get":
                (partition_id,) = arguments["ids"]
                if partition_id in direct:
                    return method, {"list": [direct[partition_id]], "notFound": []}
                return method, {"list": [], "notFound": [partition_id]}
            return name, reply
        script = Script(handler, limit=5)
        upgrade_store.final_total_check(script, ["p1", "p2"])
        return script

    def test_a_queued_partition_under_total_zero_fails(self):
        # External review F6: total 0 from the control keys, the items still queued.
        for entry in (partition(2, updates=1), partition(2, deletions=4),
                      partition(2, failed=True)):
            with self.subTest(entry=entry), self.assertRaises(GateError):
                self.check({"ids": [], "total": 0}, direct={"p2": entry})
        script = self.check({"ids": [], "total": 0})
        self.assertEqual([call[1].get("ids") for call in script.calls[1:]], [["p1"], ["p2"]])

    def test_total_zero_and_no_ids_passes(self):
        script = self.check({"ids": [], "total": 0})
        self.assertTrue(script.calls[0][1]["calculateTotal"])
        self.assertEqual(script.calls[0][1]["filter"], {"index": "email"})

    def test_malformed_totals_fail(self):
        for reply in ({"ids": []}, {"ids": [], "total": "0"}, {"ids": ["p1"], "total": 0},
                      {"total": 0}, {"ids": [], "total": 1}, {"ids": [], "total": False},
                      {"ids": [], "total": 0.0}):
            with self.subTest(reply=reply), self.assertRaises(GateError):
                self.check(reply)

    def test_a_method_error_fails(self):
        with self.assertRaises(GateError):
            self.check({"type": "invalidArguments"}, name="error")


def task(task_id, account, status="Pending", due="2026-12-12T08:01:00Z", **extra):
    return {"id": task_id, "@type": "AccountMaintenance", "accountId": account,
            "maintenanceType": "reindex",
            "status": {"@type": status, "createdAt": "2026-12-12T08:00:00Z", "due": due},
            **extra}


class TaskWaiterTests(unittest.TestCase):
    ACCOUNTS = {"o1": "a", "k2": "b"}
    TASKS = {"o1": "t1", "k2": "t2"}

    def test_creation_requests_a_future_due_and_records_ids(self):
        def handler(method, arguments, count):
            create = arguments["create"]
            return "x:Task/set", {"created": {key: {"id": "t-" + key} for key in create}}
        script = Script(handler)
        tasks, due = upgrade_store.create_reindex_tasks(script, self.ACCOUNTS, 60,
                                                        clock=lambda: NOW)
        self.assertEqual(tasks, {"o1": "t-o1", "k2": "t-k2"})
        self.assertEqual(due, "2026-12-12T08:01:00Z")
        created = script.calls[0][1]["create"]["o1"]
        self.assertEqual(created, {"@type": "AccountMaintenance", "accountId": "a",
                                   "maintenanceType": "reindex",
                                   "status": {"@type": "Pending", "due": due}})

    def test_not_created_fails(self):
        script = Script(lambda method, arguments, count: (
            "x:Task/set", {"notCreated": {"o1": {"type": "invalidProperties"}},
                           "created": {"k2": {"id": "t2"}}}))
        with self.assertRaises(GateError) as caught:
            upgrade_store.create_reindex_tasks(script, self.ACCOUNTS, 60, clock=lambda: NOW)
        self.assertIn("o1", str(caught.exception))
        script = Script(lambda method, arguments, count: ("error", {"type": "forbidden"}))
        with self.assertRaises(GateError):
            upgrade_store.create_reindex_tasks(script, self.ACCOUNTS, 60, clock=lambda: NOW)

    def seen(self, listed, not_found=(), now=NOW):
        script = Script(lambda method, arguments, count: (
            "x:Task/get", {"list": listed, "notFound": list(not_found)}))
        upgrade_store.check_seen(script, self.TASKS, self.ACCOUNTS, clock=lambda: now)

    def test_seen_passes_for_pending_future_tasks(self):
        self.seen([task("t1", "a"), task("t2", "b")])

    def test_an_unseen_task_fails(self):
        with self.assertRaises(GateError) as caught:
            self.seen([task("t1", "a")], not_found=["t2"])
        self.assertIn("not seen", str(caught.exception))
        self.assertIn("t2", str(caught.exception))

    def test_a_due_time_already_past_is_a_harness_error(self):
        with self.assertRaises(HarnessError) as caught:
            self.seen([task("t1", "a"), task("t2", "b")],
                      now=NOW + datetime.timedelta(seconds=61))
        self.assertIn("hold window too short", str(caught.exception))

    def test_a_task_of_another_kind_or_account_fails(self):
        for listed in ([task("t1", "b"), task("t2", "b")],
                       [task("t1", "a", maintenanceType="purge"), task("t2", "b")],
                       [task("t1", "a", status="Retry"), task("t2", "b")]):
            with self.subTest(listed=listed), self.assertRaises(GateError):
                self.seen(listed)

    def wait(self, handler, bound=60, limit=200):
        clock = Clock()
        return upgrade_store.wait_retired(Script(handler, limit=limit), self.TASKS, bound,
                                          sleep=clock.sleep, clock=clock)

    def test_retired_tasks_pass(self):
        def handler(method, arguments, count):
            if count < 3:
                return "x:Task/get", {"list": [task("t1", "a"), task("t2", "b")],
                                      "notFound": []}
            return "x:Task/get", {"list": [], "notFound": ["t1", "t2"]}
        self.assertEqual(self.wait(handler), 3)

    def test_a_delayed_account_fails_at_the_bound(self):
        def handler(method, arguments, count):
            return "x:Task/get", {"list": [task("t2", "b")], "notFound": ["t1"]}
        with self.assertRaises(GateError) as caught:
            self.wait(handler, bound=30)
        self.assertIn("t2", str(caught.exception))
        self.assertNotIn("t1", str(caught.exception))

    def test_terminal_task_states_fail_with_the_object(self):
        for status in ("Retry", "Failed", "Stalled"):
            def handler(method, arguments, count, status=status):
                return "x:Task/get", {"list": [task("t2", "b", status=status)],
                                      "notFound": ["t1"]}
            with self.subTest(status=status), self.assertRaises(GateError) as caught:
                self.wait(handler)
            self.assertIn(status, str(caught.exception))
            self.assertIn('"accountId": "b"', str(caught.exception))


class IdentityTests(unittest.TestCase):
    def test_both_identities_parse(self):
        writer = upgrade_store.check_identity(upgrade_store.parse_identity(WRITER_LINE + "\n"),
                                              upgrade_store.WRITER, "writer")
        self.assertEqual(writer["source"], "adb417777a40658ef54acaf06b527dce8c6f8682")
        upgrade_store.check_identity(upgrade_store.parse_identity(CANDIDATE_LINE),
                                     upgrade_store.CANDIDATE, "candidate")

    def test_an_incorrect_identity_fails(self):
        for text, expected in ((CANDIDATE_LINE, upgrade_store.WRITER),
                               (WRITER_LINE, upgrade_store.CANDIDATE),
                               (WRITER_LINE.replace("clean", "dirty"), upgrade_store.WRITER),
                               (WRITER_LINE.replace("v1.0.3", "v1.0.2"), upgrade_store.WRITER),
                               ("Stalwart Server v1.2.3", upgrade_store.CANDIDATE),
                               (WRITER_LINE + "\nextra", upgrade_store.WRITER)):
            with self.subTest(text=text), self.assertRaises(GateError):
                upgrade_store.check_identity(upgrade_store.parse_identity(text), expected, "x")

    def test_an_incorrect_hash_fails(self):
        upgrade_store.check_digest("ab" * 32, None, "x")
        upgrade_store.check_digest("ab" * 32, "AB" * 32, "x")
        with self.assertRaises(GateError):
            upgrade_store.check_digest("ab" * 32, "cd" * 32, "x")

    def test_the_same_executable_as_writer_and_candidate_fails(self):
        upgrade_store.check_pair({"sha256": "ab" * 32}, {"sha256": "cd" * 32})
        for candidate in ("ab" * 32, "AB" * 32):
            with self.subTest(candidate=candidate), self.assertRaises(GateError):
                upgrade_store.check_pair({"sha256": "ab" * 32}, {"sha256": candidate})


class Roots(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="upgrade-store-test-")).resolve()

    def tearDown(self):
        for path in [self.root, *self.root.rglob("*")]:
            if not path.is_symlink():
                with contextlib.suppress(OSError):
                    os.chmod(path, 0o700)
        shutil.rmtree(self.root, ignore_errors=True)

    def make_seed(self):
        seed = self.root / "seed" / "state"
        (seed / "data").mkdir(parents=True)
        (seed / "data" / "CURRENT").write_text("MANIFEST-000001\n")
        (seed / "data" / "OPTIONS-000007").write_text("[DBOptions]\n  wal_dir=\n")
        (seed / "data" / "000009.sst").write_bytes(os.urandom(512))
        (seed / "store.json").write_text(json.dumps({"@type": "RocksDb",
                                                     "path": str(seed / "data")}))
        digest = upgrade_store.tree_digest(seed)
        upgrade_store.seal(seed)
        return seed, digest


class LaneCopyTests(Roots):
    def test_a_lane_is_an_independent_copy_pointing_into_itself(self):
        seed, digest = self.make_seed()
        upgrade_store.check_sealed(seed)
        lane = upgrade_store.copy_lane(seed, seed, self.root / "lane", digest)
        config = json.loads((lane / "store.json").read_text())
        self.assertEqual(config["path"], str(lane / "data"))
        self.assertEqual(upgrade_store.tree_digest(seed), digest)

    def test_escaped_absolute_paths_fail(self):
        seed, digest = self.make_seed()
        lane = self.root / "lane"
        for config in ({"@type": "RocksDb", "path": "/var/lib/stalwart/data"},
                       {"@type": "RocksDb", "path": str(lane / ".." / "seed" / "state")},
                       {"@type": "RocksDb", "path": str(seed / "data")}):
            with self.subTest(config=config), self.assertRaises(GateError):
                upgrade_store.check_config_paths(config, lane, seed)
        with self.assertRaises(GateError):
            upgrade_store.rewrite_config({"path": "/elsewhere/data"}, seed, lane)

    def test_a_path_escaping_through_a_symbolic_link_fails(self):
        seed, digest = self.make_seed()
        lane = upgrade_store.copy_lane(seed, seed, self.root / "lane", digest)
        shutil.rmtree(lane / "data")
        (lane / "data").symlink_to(self.root / "outside", target_is_directory=True)
        with self.assertRaises(GateError):
            upgrade_store.check_config_paths({"path": str(lane / "data")}, lane, seed)

    def test_a_copied_absolute_path_fails(self):
        seed, digest = self.make_seed()
        lane = upgrade_store.copy_lane(seed, seed, self.root / "lane", digest)
        (lane / "data" / "OPTIONS-000007").write_text(f"[DBOptions]\n  wal_dir={seed}/data\n")
        with self.assertRaises(GateError):
            upgrade_store.check_copied_paths(lane, seed)

    def test_hard_links_to_the_seed_fail(self):
        seed, digest = self.make_seed()
        lane = upgrade_store.copy_lane(seed, seed, self.root / "lane", digest)
        (lane / "data" / "000009.sst").unlink()
        os.link(seed / "data" / "000009.sst", lane / "data" / "000009.sst")
        with self.assertRaises(GateError):
            upgrade_store.check_independent(seed, lane)

    def test_hard_links_and_symbolic_links_inside_a_lane_fail(self):
        seed, digest = self.make_seed()
        lane = upgrade_store.copy_lane(seed, seed, self.root / "lane", digest)
        os.link(lane / "data" / "CURRENT", lane / "data" / "CURRENT.extra")
        with self.assertRaises(GateError):
            upgrade_store.check_independent(seed, lane)
        (lane / "data" / "CURRENT.extra").unlink()
        (lane / "data" / "link").symlink_to(seed / "data" / "CURRENT")
        with self.assertRaises(GateError):
            upgrade_store.check_independent(seed, lane)

    def test_a_shared_writable_seed_fails(self):
        seed, digest = self.make_seed()
        os.chmod(seed / "data" / "000009.sst", 0o644)
        with self.assertRaises(GateError):
            upgrade_store.check_sealed(seed)
        with self.assertRaises(GateError):
            upgrade_store.copy_lane(seed, seed, self.root / "lane", digest)

    def test_a_restore_starting_from_candidate_state_fails(self):
        seed, digest = self.make_seed()
        lane = upgrade_store.copy_lane(seed, seed, self.root / "lane", digest)
        (lane / "data" / "000010.sst").write_bytes(b"candidate write")
        with self.assertRaises(GateError):
            upgrade_store.copy_lane(lane, seed, self.root / "lane-2", digest)
        os.chmod(seed / "data", 0o755)
        (seed / "data" / "000010.sst").write_bytes(b"candidate write")
        os.chmod(seed / "data" / "000010.sst", 0o444)
        os.chmod(seed / "data", 0o555)
        with self.assertRaises(GateError) as caught:
            upgrade_store.copy_lane(seed, seed, self.root / "lane-3", digest)
        self.assertIn("seed changed", str(caught.exception))
        self.assertFalse((self.root / "lane-3").exists())

    def test_nested_state_roots_fail(self):
        upgrade_store.check_distinct_roots([self.root / "a", self.root / "b"])
        for roots in ([self.root / "a", self.root / "a"],
                      [self.root / "a", self.root / "a" / "b"],
                      [self.root / "a" / "b", self.root]):
            with self.subTest(roots=roots), self.assertRaises(GateError):
                upgrade_store.check_distinct_roots(roots)


class FlagTests(unittest.TestCase):
    ADMIN = ("admin", "secret")

    def env(self, flags, base=None):
        return upgrade_store.launch_env(base or {"PATH": "/usr/bin"}, self.ADMIN,
                                        "http://127.0.0.1:1", flags)

    def test_only_the_selected_flags_reach_a_launch(self):
        env = self.env({"STALWART_CONVERT_LEGACY_VACATION": "apply",
                        "STALWART_UPDATE_ROLE_PERMISSIONS": "true"},
                       base={"PATH": "/usr/bin", "STALWART_CONVERT_LEGACY_VACATION": "check",
                             "STALWART_ROLE": "x", "ZA_KEY_IDLE_SECS": "1",
                             "CONFIG_PATH": "/x"})
        self.assertEqual(env["STALWART_CONVERT_LEGACY_VACATION"], "apply")
        self.assertEqual(env["STALWART_UPDATE_ROLE_PERMISSIONS"], "true")
        for name in ("STALWART_ROLE", "ZA_KEY_IDLE_SECS", "CONFIG_PATH"):
            self.assertNotIn(name, env)
        self.assertEqual(env["STALWART_RECOVERY_ADMIN"], "admin:secret")

    def test_an_ordinary_start_clears_the_flags(self):
        env = self.env({}, base={"PATH": "/usr/bin",
                                 "STALWART_CONVERT_LEGACY_VACATION": "apply",
                                 "STALWART_UPDATE_ROLE_PERMISSIONS": "true"})
        self.assertNotIn("STALWART_CONVERT_LEGACY_VACATION", env)
        self.assertNotIn("STALWART_UPDATE_ROLE_PERMISSIONS", env)

    def test_other_flags_and_values_are_refused(self):
        for flags in ({"STALWART_RECOVERY_MODE": "1"},
                      {"STALWART_CONVERT_LEGACY_VACATION": "yes"},
                      {"STALWART_UPDATE_ROLE_PERMISSIONS": "1"}):
            with self.subTest(flags=flags), self.assertRaises(GateError):
                upgrade_store.check_flags(flags)

    def test_a_dropped_conversion_flag_fails(self):
        summary = "legacy vacation apply: accounts 9 candidates 0 converted 0 conflicts 0\n"
        found = upgrade_store.vacation_outcome("boot\n" + summary, "apply")
        self.assertEqual(found["accounts"], 9)
        with self.assertRaises(GateError):
            upgrade_store.vacation_outcome("boot\nready\n", "apply")
        with self.assertRaises(GateError):
            upgrade_store.vacation_outcome(summary.replace("apply", "check"), "apply")
        with self.assertRaises(GateError):
            upgrade_store.vacation_outcome(summary, None)
        self.assertIsNone(upgrade_store.vacation_outcome("boot\n", None))

    def test_a_dropped_role_flag_fails(self):
        before = {"r1": ["a", "b"], "r2": ["c"]}
        upgrade_store.check_role_update(before, {"r1": ["a", "b", "n"], "r2": ["c"]}, True)
        upgrade_store.check_role_update(before, dict(before), False)
        for after, updated in ((dict(before), True),
                               ({"r1": ["a"], "r2": ["c", "n"]}, True),
                               ({"r1": ["a", "b", "n"], "r2": ["c"]}, False),
                               ({"r1": ["a", "b"]}, False)):
            with self.subTest(after=after, updated=updated), self.assertRaises(GateError):
                upgrade_store.check_role_update(before, after, updated)


def fixture_record():
    accounts = {name: {"address": f"{name}@x.test", "registry": "b", "mail": "b",
                       "number": 1, "key": name != "o1"} for name in ("o1", "k1", "k2", "k3")}
    return {"accounts": accounts, "ports": {"http": 1, "imap": 2, "smtp": 3},
            "o1": {"needle": "m1", "decoy": "m2", "needle_uid": 1, "decoy_uid": 2,
                   "probe_old": []},
            "keys": {name: {"needle": "m1", "decoy": "m2", "email_state": "s",
                            "query_state": "q"} for name in ("k1", "k2", "k3")},
            "roles": {"r1": ["a"]}, "base": {"accounts": ["ordinary"]}}


class FixtureTests(unittest.TestCase):
    def test_a_complete_fixture_passes(self):
        upgrade_store.validate_fixture(fixture_record())

    def test_a_missing_fixture_fails(self):
        for path in (("accounts", "k2"), ("o1", "needle_uid"), ("keys", "k3", "email_state"),
                     ("ports", "imap"), ("roles",), ("keys", "k1", "needle")):
            record = fixture_record()
            target = record
            for key in path[:-1]:
                target = target[key]
            del target[path[-1]]
            with self.subTest(path=path), self.assertRaises(GateError):
                upgrade_store.validate_fixture(record)

    def test_an_old_probe_that_matched_is_an_observation(self):
        record = fixture_record()
        record["o1"]["probe_old"] = ["m1"]
        upgrade_store.validate_fixture(record)

    def test_a_malformed_old_probe_fails(self):
        for value in ("m1", {"m1": 1}, [1]):
            record = fixture_record()
            record["o1"]["probe_old"] = value
            with self.subTest(value=value), self.assertRaises(GateError):
                upgrade_store.validate_fixture(record)

    def test_a_run_ends_passed_or_failed(self):
        record = fixture_record()
        record["o1"]["probe_old"] = ["m1"]
        self.assertEqual(upgrade_store.verdict(record, failed=False), (0, "PASSED"))
        self.assertEqual(upgrade_store.verdict(record, failed=True), (1, "FAILED"))
        self.assertFalse(hasattr(upgrade_store, "DIAGNOSTIC_EXIT"))

    def test_the_gate_baseline_probe_is_recorded_not_required(self):
        for found in ([], ["m1"]):
            lane = BaselineLane(found)
            with self.subTest(found=found):
                upgrade_store.baseline_probe(lane)
                self.assertEqual(lane.record["observations"]["gate baseline probe"], found)

    def test_an_unavailable_baseline_probe_fails(self):
        with self.assertRaises(GateError):
            upgrade_store.baseline_probe(BaselineLane(None))


class BaselineMail:
    def __init__(self, found):
        self.found = found

    def query(self, actor, target, condition):
        return None if self.found is None else (self.found, "state")


class BaselineLane:
    """A lane whose O1 probe answers a fixed result."""

    name = "gate"

    def __init__(self, found):
        self.record = {}
        self.lines = []
        self.mail = BaselineMail(found)

    def log(self, line):
        self.lines.append(line)


class QuiesceTests(unittest.TestCase):
    NOW = "2026-12-12T08:00:00Z"
    LATER = {"@type": "StoreMaintenance",
             "status": {"@type": "Pending", "due": "2026-12-12T09:00:00Z"}}

    def test_quiet_with_tasks_scheduled_later(self):
        self.assertTrue(upgrade_store.quiesced([], [], [self.LATER], self.NOW))

    def test_outstanding_queue_work_is_not_quiet(self):
        due = {"@type": "MergeThreads",
               "status": {"@type": "Pending", "due": "2026-12-12T07:59:00Z"}}
        for queued, indexes, tasks in ((["q1"], [], []),
                                       ([], [partition(1, updates=1)], []),
                                       ([], [partition(1, deletions=2)], []),
                                       ([], [], [due]),
                                       ([], [], [{"@type": "MergeThreads"}])):
            with self.subTest(queued=queued, indexes=indexes, tasks=tasks):
                self.assertFalse(upgrade_store.quiesced(queued, indexes, tasks, self.NOW))

    def test_a_partition_found_directly_is_not_quiet(self):
        # External review F6: the listing is empty, the explicit read still finds work.
        self.assertFalse(upgrade_store.quiesced([], [], [], self.NOW,
                                                [partition(1, updates=1)]))
        with self.assertRaises(GateError):
            upgrade_store.quiesced([], [], [], self.NOW, [partition(1, failed=True)])
        self.assertTrue(upgrade_store.quiesced([], [], [], self.NOW, []))

    def test_a_failed_partition_found_directly_fails_while_mail_is_queued(self):
        # External review F6 follow-up: a queued message does not skip the direct reads'
        # failure check; the same GateError as without mail.
        with self.assertRaises(GateError):
            upgrade_store.quiesced(["q1"], [], [], self.NOW, [partition(1, failed=True)])
        with self.assertRaises(GateError):
            upgrade_store.quiesced(["q1"], [], [], self.NOW,
                                   [partition(1, updates=1), partition(2, failed=True)])
        self.assertFalse(upgrade_store.quiesced(["q1"], [], [], self.NOW,
                                                [partition(1, updates=1)]))
        self.assertFalse(upgrade_store.quiesced(["q1"], [], [], self.NOW, []))

    def test_failed_work_fails(self):
        for indexes, tasks in (([partition(1, failed=True)], []),
                               ([], [{"@type": "MergeThreads",
                                      "status": {"@type": "Failed"}}]),
                               ([], [{"@type": "MergeThreads",
                                      "status": {"@type": "Stalled"}}])):
            with self.subTest(indexes=indexes, tasks=tasks), self.assertRaises(GateError):
                upgrade_store.quiesced([], indexes, tasks, self.NOW)
        with self.assertRaises(GateError):
            upgrade_store.quiesced(None, [], [], self.NOW)


INSPECTION = textwrap.dedent("""\
    upgrade-store-inspector 1
    field152 account=4 len=120 first=01
    field152 account=5 len=0 first=none
    link account=4 hash={a}
    link account=4 hash={b}
    end field152=2 links=2
    """).format(a="aa" * 32, b="bb" * 32)


class InspectionTests(unittest.TestCase):
    def test_a_report_decodes(self):
        found = upgrade_store.parse_inspection(INSPECTION)
        self.assertEqual(found["field152"], {4: 1, 5: None})
        self.assertEqual(found["links"], {4: {"aa" * 32, "bb" * 32}})

    def test_malformed_reports_fail(self):
        lines = INSPECTION.splitlines()
        for text in ("\n".join(lines[:-1]) + "\n",
                     INSPECTION.replace("links=2", "links=3"),
                     INSPECTION.replace("upgrade-store-inspector 1", "ldb"),
                     INSPECTION.replace("first=01", "first=1"),
                     INSPECTION.replace("hash=" + "aa" * 32, "hash=aa"),
                     INSPECTION.replace("account=5 len=0 first=none",
                                        "account=4 len=0 first=none"),
                     INSPECTION + "extra\n", ""):
            with self.subTest(text=text), self.assertRaises(GateError):
                upgrade_store.parse_inspection(text)

    def test_the_inspector_refuses_a_running_copy(self):
        with tempfile.TemporaryDirectory() as raw:
            tool = Path(raw) / "inspector"
            tool.write_text("#!/bin/sh\nexit 0\n")
            tool.chmod(0o700)
            inspector = upgrade_store.Inspector(tool, Path(raw))
            with self.assertRaises(GateError):
                inspector.inspect(Path(raw), running=True)


STAND_IN = textwrap.dedent('''\
    import http.server, json, os, signal, sys, time, urllib.parse
    MODE, SIDE = {mode!r}, {side!r}
    with open(os.path.join(SIDE, "pids"), "a") as out:
        out.write(str(os.getpid()) + "\\n")
    with open(os.path.join(SIDE, "env-" + str(os.getpid())), "w") as out:
        json.dump({{k: v for k, v in os.environ.items() if k.startswith("STALWART_")}}, out)
    if "--version" in sys.argv:
        print({line!r})
        sys.exit(0)
    if MODE == "exit":
        sys.exit(1)
    if MODE == "preflight":
        print("legacy vacation check: accounts 3 candidates 0 converted 0 conflicts 0")
        sys.exit(3)
    if MODE == "ignore-term":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    elif MODE == "term-fail":
        signal.signal(signal.SIGTERM, lambda s, f: os._exit(3))
    else:
        signal.signal(signal.SIGTERM, lambda s, f: os._exit(0))

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            body = json.dumps({{"primaryAccounts": {{"urn:stalwart:jmap": "a"}}}}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    port = urllib.parse.urlsplit(os.environ["STALWART_PUBLIC_URL"]).port
    http.server.ThreadingHTTPServer.allow_reuse_address = True
    http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
''')


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class ProcessTests(Roots):
    def setUp(self):
        super().setUp()
        self.side = self.root / "side"
        self.side.mkdir()
        self.logs = self.root / "logs"
        self.logs.mkdir()
        self.state = self.root / "state"
        self.state.mkdir()
        (self.state / "store.json").write_text("{}")

    def tearDown(self):
        for pid in self.pids():
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)
        super().tearDown()

    def pids(self):
        path = self.side / "pids"
        return [int(line) for line in path.read_text().split()] if path.exists() else []

    def stand_in(self, mode, line=CANDIDATE_LINE):
        path = self.root / f"stand-in-{mode}"
        path.write_text(f"#!{sys.executable} -I\n"
                        + STAND_IN.format(mode=mode, side=str(self.side), line=line))
        path.chmod(0o700)
        return path

    def server(self, mode, label="lane", record=None):
        record = record or {"ports": {"http": free_port(), "imap": free_port(),
                                      "smtp": free_port()}}
        redactor = upgrade_store.runner.Redactor()
        return upgrade_store.LaneServer(self.stand_in(mode), self.state, record,
                                        ("admin", "secret"), redactor, self.logs, label)

    def assert_gone(self):
        for pid in self.pids():
            with self.assertRaises(ProcessLookupError, msg="stand-in left running"):
                os.kill(pid, 0)

    def test_a_clean_stop_passes_and_flags_reach_only_their_start(self):
        server = self.server("serve")
        server.start(flags={"STALWART_UPDATE_ROLE_PERMISSIONS": "true"})
        server.stop_clean()
        server.start()
        server.stop_clean()
        envs = [json.loads((self.side / f"env-{pid}").read_text()) for pid in self.pids()]
        self.assertEqual(envs[0].get("STALWART_UPDATE_ROLE_PERMISSIONS"), "true")
        self.assertNotIn("STALWART_UPDATE_ROLE_PERMISSIONS", envs[1])
        self.assertEqual(len(server.starts), 2)
        self.assertNotEqual(server.starts[0]["log"], server.starts[1]["log"])
        self.assert_gone()

    def test_copies_that_reuse_ports_are_serialized(self):
        # Two lanes' servers on the seed's ports: the second may start only once the first
        # has stopped, and a refused start launches nothing.
        first = self.server("serve", "first")
        shared = {"ports": {"http": first.http_port, "imap": first.imap_port,
                            "smtp": first.smtp_port}}
        second = self.server("serve", "second", shared)
        first.start()
        with self.assertRaises(GateError) as caught:
            second.start()
        self.assertIn("first", str(caught.exception))
        self.assertEqual(second.starts, [])
        self.assertEqual(len(self.pids()), 1)
        first.stop_clean()
        second.start()
        second.stop_clean()
        self.assert_gone()

    def test_ports_are_released_however_a_start_ends(self):
        shared = {"ports": {"http": free_port(), "imap": free_port(), "smtp": free_port()}}
        with self.assertRaises(GateError):
            self.server("exit", "exits", shared).start()
        self.server("preflight", "checks", shared).preflight(
            {"STALWART_CONVERT_LEGACY_VACATION": "check"})
        stubborn = self.server("ignore-term", "stubborn", shared)
        stubborn.start()
        with self.assertRaises(GateError):
            stubborn.stop_clean(timeout=2)
        killed = self.server("serve", "killed", shared)
        killed.interrupt({}, 0.5)
        closed = self.server("serve", "closed", shared)
        closed.start()
        closed.close()
        last = self.server("serve", "last", shared)
        last.start()
        last.stop_clean()
        self.assert_gone()

    def test_a_failed_stop_fails_and_the_process_is_killed(self):
        server = self.server("ignore-term")
        server.start()
        started = time.monotonic()
        with self.assertRaises(GateError) as caught:
            server.stop_clean(timeout=2)
        self.assertLess(time.monotonic() - started, 30)
        self.assertIn("did not stop", str(caught.exception))
        self.assert_gone()

    def test_a_stop_with_a_failing_status_fails(self):
        server = self.server("term-fail")
        server.start()
        with self.assertRaises(GateError) as caught:
            server.stop_clean(timeout=10)
        self.assertIn("status 3", str(caught.exception))
        self.assert_gone()

    def test_an_exit_before_readiness_is_not_a_preflight(self):
        server = self.server("exit")
        with self.assertRaises(GateError) as caught:
            server.start()
        self.assertIn("exited before readiness", str(caught.exception))
        server = self.server("preflight", "preflight")
        status, output = server.preflight({"STALWART_CONVERT_LEGACY_VACATION": "check"})
        self.assertEqual(status, 3)
        self.assertEqual(upgrade_store.vacation_outcome(output, "check")["accounts"], 3)
        server = self.server("serve", "late")
        with self.assertRaises(GateError):
            server.preflight({"STALWART_CONVERT_LEGACY_VACATION": "check"}, timeout=2)
        self.assert_gone()

    def test_binary_identity_checks_version_and_digest(self):
        binary = self.stand_in("serve", line=WRITER_LINE)
        identity = upgrade_store.binary_identity(binary, upgrade_store.WRITER, "writer")
        self.assertEqual(identity["sha256"], upgrade_store.sha256_file(binary))
        with self.assertRaises(GateError):
            upgrade_store.binary_identity(binary, upgrade_store.WRITER, "writer",
                                          expected_sha="00" * 32)
        with self.assertRaises(GateError):
            upgrade_store.binary_identity(binary, upgrade_store.CANDIDATE, "candidate")
        with self.assertRaises(GateError):
            upgrade_store.binary_identity(binary, upgrade_store.WRITER, "writer",
                                          expected_source="0" * 40)


# Copy B's checks (part B1): each failure the plan names must end in a gate failure.

LEAK_REPORT = textwrap.dedent("""\
    upgrade-store-leak-scan 1
    cf name=k values=4 scanned=4 unscanned=0 frames=0 lz4=0
    cf name=p values=10 scanned=10 unscanned=0 frames=6 lz4=0
    cf name=t values=3 scanned=3 unscanned=0 frames=1 lz4=1
    hit label=control-mail cf=t keys=0 values=1
    hit label=control-event cf=p keys=0 values=1
    end values=17 scanned=17 unscanned=0
    """)
LEAK_MARKERS = {"private-mail": "private", "private-event": "private",
                "control-mail": "control", "control-event": "control"}


class CopyBCheckTests(unittest.TestCase):
    def test_a_refusal_passes(self):
        upgrade_store.expect_refused((400, {"error": "invalid_grant"}), "a refusal")

    def test_a_refresh_answer_accepted_where_refusal_required_fails(self):
        for answer in ((200, {"access_token": "a", "token_type": "bearer",
                              "refresh_token": "r"}),
                       (400, {"error": "invalid_request"}), (500, {}),
                       (400, {"error": "invalid_grant", "access_token": "a"})):
            with self.subTest(answer=answer), self.assertRaises(GateError):
                upgrade_store.expect_refused(answer, "a refusal")

    def test_a_retry_inside_the_window_returns_the_same_refresh_token(self):
        first = (200, {"access_token": "a1", "refresh_token": "r1~s"})
        upgrade_store.expect_retry(first, (200, {"access_token": "a2",
                                                 "refresh_token": "r1~s"}))
        for second in ((400, {"error": "invalid_grant"}),
                       (200, {"access_token": "a2", "refresh_token": "r2~t"}),
                       (200, {"access_token": "a2"}), (200, {"refresh_token": "r1~s"})):
            with self.subTest(second=second), self.assertRaises(GateError):
                upgrade_store.expect_retry(first, second)

    def test_a_grantee_read_after_revocation_fails(self):
        for read in (403, 404):
            upgrade_store.expect_grantee_denied(read, 403, "after the revocation")
        for read, write in ((200, 403), (207, 403), (403, 201), (404, 204), (500, 403)):
            with self.subTest(read=read, write=write), self.assertRaises(GateError):
                upgrade_store.expect_grantee_denied(read, write, "after the revocation")

    def test_an_invitation_applied_twice_or_not_at_all_fails(self):
        upgrade_store.expect_applied_once(["other", "invite"], "invite", "the drain")
        for uids in ([], ["other"], ["invite", "invite"], ["invite", "other", "invite"]):
            with self.subTest(uids=uids), self.assertRaises(GateError):
                upgrade_store.expect_applied_once(uids, "invite", "the drain")

    def test_a_clean_leak_scan_passes(self):
        report = upgrade_store.parse_leak_report(LEAK_REPORT)
        summary = upgrade_store.leak_verdict(report, {}, LEAK_MARKERS)
        self.assertEqual(summary["controls"], {"control-mail": 1, "control-event": 1})
        self.assertEqual(summary["values"], 17)

    def test_a_leak_scan_that_finds_a_private_marker_fails(self):
        for line in ("hit label=private-mail cf=p keys=0 values=1",
                     "hit label=private-event cf=k keys=1 values=0"):
            text = LEAK_REPORT.replace("end values", line + "\nend values")
            report = upgrade_store.parse_leak_report(text)
            with self.subTest(line=line), self.assertRaises(GateError):
                upgrade_store.leak_verdict(report, {}, LEAK_MARKERS)
        report = upgrade_store.parse_leak_report(LEAK_REPORT)
        with self.assertRaises(GateError):
            upgrade_store.leak_verdict(report, {"private-event": 1}, LEAK_MARKERS)

    def test_a_leak_scan_whose_positive_control_is_missing_fails(self):
        text = LEAK_REPORT.replace("hit label=control-event cf=p keys=0 values=1\n", "")
        report = upgrade_store.parse_leak_report(text)
        with self.assertRaises(GateError):
            upgrade_store.leak_verdict(report, {}, LEAK_MARKERS)
        # A control found only in a log is not found in the store.
        with self.assertRaises(GateError):
            upgrade_store.leak_verdict(report, {"control-event": 3}, LEAK_MARKERS)

    def test_a_leak_scan_with_unscanned_values_fails(self):
        text = (LEAK_REPORT
                .replace("cf name=t values=3 scanned=3 unscanned=0",
                         "cf name=t values=3 scanned=2 unscanned=1")
                .replace("hit label=control-mail",
                         "unscanned cf=t class=encrypted count=1\nhit label=control-mail")
                .replace("scanned=17 unscanned=0", "scanned=16 unscanned=1"))
        report = upgrade_store.parse_leak_report(text)
        with self.assertRaises(GateError):
            upgrade_store.leak_verdict(report, {}, LEAK_MARKERS)

    def test_malformed_leak_reports_fail(self):
        for text in ("", LEAK_REPORT.replace("leak-scan 1", "leak-scan 2"),
                     LEAK_REPORT.replace("end values=17", "end values=18"),
                     LEAK_REPORT.replace("scanned=17 unscanned=0", "scanned=16 unscanned=0"),
                     LEAK_REPORT.replace("hit label=control-mail cf=t",
                                         "hit label=unknown cf=t"),
                     LEAK_REPORT.replace("hit label=control-mail cf=t",
                                         "hit label=control-event cf=p"),
                     LEAK_REPORT + "extra\n",
                     "\n".join(LEAK_REPORT.splitlines()[:-1]) + "\n"):
            with self.subTest(text=text), self.assertRaises(GateError):
                upgrade_store.leak_verdict(upgrade_store.parse_leak_report(text), {},
                                           LEAK_MARKERS)

    def test_log_hits_are_counted_per_marker(self):
        with tempfile.TemporaryDirectory() as raw:
            first, second = Path(raw) / "a.log", Path(raw) / "b.log"
            first.write_text("x za-upgrade-private-aaaaaaaaaaaa y\n")
            second.write_text("nothing\n")
            hits = upgrade_store.scan_logs(
                [first, second], {"private-mail": "za-upgrade-private-aaaaaaaaaaaa",
                                  "private-event": "za-upgrade-private-bbbbbbbbbbbb"})
            self.assertEqual(hits, {"private-mail": 1})

    def test_the_token_record_report_decodes(self):
        text = ("upgrade-store-tokens 1\nfield153 account=4 grants=1,9\n"
                "field153 account=5 grants=\nend field153=2\n")
        self.assertEqual(upgrade_store.parse_tokens(text), {4: [1, 9], 5: []})
        for bad in (text.replace("field153=2", "field153=3"), text.replace("1,9", "9,1"),
                    text.replace("tokens 1", "tokens 2"), text + "x\n",
                    text.replace("account=5", "account=4")):
            with self.subTest(bad=bad), self.assertRaises(GateError):
                upgrade_store.parse_tokens(bad)


def production_record():
    accounts = {name: {"address": f"{name}@x.test", "registry": "b", "mail": "b", "number": n}
                for n, name in enumerate(upgrade_store.PRODUCTION_ACCOUNTS, 7)}
    return {"accounts": accounts,
            "keys": {name: {"message": "m", "email_state": "s"}
                     for name in upgrade_store.PRODUCTION_KEYS},
            "grants": {kind: {"id": "c", "number": n}
                       for n, kind in enumerate(upgrade_store.OAUTH_KINDS, 2)},
            "shared": {"uid": "u", "path": "/p/"}, "invite": {"uid": "i"},
            "app_password": {"credential_id": 1}, "pins": {"count": 2}}


class ProductionRecordTests(unittest.TestCase):
    def test_a_complete_production_record_passes(self):
        upgrade_store.validate_production({"production": production_record()})

    def test_a_missing_production_entry_fails(self):
        for path in (("grants", "inside"), ("invite", "uid"), ("keys", "base-keybeta"),
                     ("accounts", "base-ordinary"), ("app_password", "credential_id")):
            record = production_record()
            del record[path[0]][path[1]]
            with self.subTest(path=path), self.assertRaises(GateError):
                upgrade_store.validate_production({"production": record})

    def test_the_token_record_must_hold_exactly_the_named_grants(self):
        record = {"production": production_record()}
        owner = record["production"]["accounts"]["base-keyalpha"]["number"]
        upgrade_store.expect_token_grants(record, {owner: [2, 3, 4]},
                                          set(upgrade_store.OAUTH_KINDS), "t")
        upgrade_store.expect_token_grants(record, {owner: [3]}, {"inside"}, "t")
        for found in ({owner: [2, 3]}, {owner: [3, 4]}, {}, {owner + 1: [3]}):
            with self.subTest(found=found), self.assertRaises(GateError):
                upgrade_store.expect_token_grants(record, found, {"inside"}, "t")


RAW_REPORT = textwrap.dedent("""\
    upgrade-store-raw-scan 1
    kind name=sst files=3 bytes=4096 frames=12 lz4=30 unscanned=0
    kind name=wal files=1 bytes=2048 frames=2 lz4=0 unscanned=0
    kind name=other files=4 bytes=100 frames=0 lz4=0 unscanned=0
    hit label=control-mail kind=sst files=1
    hit label=control-event kind=wal files=1
    end files=8 bytes=6244 unscanned=0
    """)


class RawPassTests(unittest.TestCase):
    """The raw pass over every file of the stopped store: its report and its gate."""

    def test_a_clean_raw_pass_passes(self):
        report = upgrade_store.parse_raw_report(RAW_REPORT)
        summary = upgrade_store.raw_verdict(report, LEAK_MARKERS)
        self.assertEqual(summary["controls"], {"control-mail": 1, "control-event": 1})
        self.assertEqual(summary["files"], 8)

    def test_a_private_hit_fails(self):
        for line in ("hit label=private-mail kind=sst files=1",
                     "hit label=private-event kind=other files=2"):
            report = upgrade_store.parse_raw_report(
                RAW_REPORT.replace("end files", line + "\nend files"))
            with self.subTest(line=line), self.assertRaises(GateError):
                upgrade_store.raw_verdict(report, LEAK_MARKERS)

    def test_a_missing_control_fails(self):
        report = upgrade_store.parse_raw_report(
            RAW_REPORT.replace("hit label=control-event kind=wal files=1\n", ""))
        with self.assertRaises(GateError):
            upgrade_store.raw_verdict(report, LEAK_MARKERS)

    def test_an_unscanned_region_fails(self):
        for kind, cls in (("sst", "zstd"), ("wal", "log-format")):
            text = (RAW_REPORT
                    .replace(f"kind name={kind} files=", f"kind name={kind} files=", 1))
            lines = text.splitlines()
            out = []
            for line in lines:
                if line.startswith(f"kind name={kind} "):
                    line = line.replace("unscanned=0", "unscanned=1")
                    out.append(line)
                    out.append(f"unscanned kind={kind} class={cls} count=1")
                    continue
                out.append(line.replace("end files=8 bytes=6244 unscanned=0",
                                        "end files=8 bytes=6244 unscanned=1"))
            report = upgrade_store.parse_raw_report("\n".join(out) + "\n")
            with self.subTest(kind=kind), self.assertRaises(GateError):
                upgrade_store.raw_verdict(report, LEAK_MARKERS)

    def test_malformed_raw_reports_fail(self):
        for text in ("", RAW_REPORT.replace("raw-scan 1", "raw-scan 2"),
                     RAW_REPORT.replace("end files=8", "end files=9"),
                     RAW_REPORT.replace("bytes=6244", "bytes=6245"),
                     RAW_REPORT.replace("unscanned=0\nkind name=wal",
                                        "unscanned=2\nkind name=wal"),
                     RAW_REPORT.replace("hit label=control-mail kind=sst",
                                        "hit label=unknown kind=sst"),
                     RAW_REPORT.replace("hit label=control-mail kind=sst",
                                        "hit label=control-mail kind=blob"),
                     RAW_REPORT + "extra\n"):
            with self.subTest(text=text), self.assertRaises(GateError):
                upgrade_store.raw_verdict(upgrade_store.parse_raw_report(text),
                                          LEAK_MARKERS)


class MatrixCheckTests(unittest.TestCase):
    """The control matrix's checkers: each refusal beside its positive control, the absence
    of side effects, and the end of a session at a credential change."""

    def test_a_refusal_passes(self):
        upgrade_matrix.expect_refused(("jmap-error", "forbidden"), ("jmap-error", "forbidden"),
                                      "registration options")
        upgrade_matrix.expect_refused(("http", 403), ("http", 403), "PROPPATCH")

    def test_a_refusal_answered_as_success_fails(self):
        for observed in (("created", "fixture"), ("http", 207), ("jmap-error", "invalidArguments"),
                         ("updated", "singleton"), None):
            with self.subTest(observed=observed), self.assertRaises(GateError):
                upgrade_matrix.expect_refused(observed, ("jmap-error", "forbidden"), "a refusal")

    def test_a_positive_control_that_fails_fails(self):
        upgrade_matrix.expect_served(("http", 207), ("http", 207), "an ordinary PROPPATCH")
        for observed in (("http", 403), ("http", 500), ("jmap-error", "forbidden"), None):
            with self.subTest(observed=observed), self.assertRaises(GateError):
                upgrade_matrix.expect_served(observed, ("http", 207), "an ordinary PROPPATCH")

    def test_a_side_effect_after_a_refusal_fails(self):
        upgrade_matrix.expect_unchanged({"hours": None, "rows": []},
                                        {"hours": None, "rows": []}, "the refusal")
        for after in ({"hours": {"enable": True}, "rows": []}, {"hours": None, "rows": ["x"]},
                      {"hours": None}):
            with self.subTest(after=after), self.assertRaises(GateError):
                upgrade_matrix.expect_unchanged({"hours": None, "rows": []}, after,
                                                "the refusal")

    def test_a_session_that_ends_as_documented_passes(self):
        ended = {
            "imap": {"lines": ["* BYE Account access changed"], "eof": True},
            "idle": {"lines": ["* BYE Account access changed"], "eof": True},
            "pop3": {"lines": [], "eof": True},
            "sieve": {"lines": ['NO "Account access changed"'], "eof": True},
            "smtp": {"lines": ["421 4.7.0 Account access changed"], "eof": True},
            "websocket": {"frames": [], "close": 1008, "eof": True},
            "eventsource": {"events": [], "eof": True},
        }
        for protocol, transcript in ended.items():
            with self.subTest(protocol=protocol):
                upgrade_matrix.expect_ended(protocol, transcript, "a password change")

    def test_a_session_that_survives_a_credential_change_fails(self):
        survived = {
            "imap": [{"lines": ["m9 OK NOOP completed"], "eof": False},
                     {"lines": ["* BYE x", "m9 OK done"], "eof": True},
                     {"lines": [], "eof": False}],
            "idle": [{"lines": ["i1 OK IDLE completed"], "eof": False},
                     {"lines": ["* 3 EXISTS", "* BYE Account access changed"], "eof": True}],
            "pop3": [{"lines": ["+OK 1 120"], "eof": False},
                     {"lines": ["-ERR refused"], "eof": True}, {"lines": [], "eof": False}],
            "sieve": [{"lines": ['"s" ACTIVE', "OK"], "eof": False},
                      {"lines": ["NO x"], "eof": False}],
            "smtp": [{"lines": ["250 2.1.0 OK"], "eof": False},
                     {"lines": ["421 x"], "eof": False},
                     {"lines": ["421 4.3.2 localhost Session open for too long."],
                      "eof": True}],
            "websocket": [{"frames": ["Response"], "close": None, "eof": False},
                          {"frames": [], "close": 1000, "eof": True},
                          {"frames": ["StateChange"], "close": 1008, "eof": True}],
            "eventsource": [{"events": ["state"], "eof": False},
                            {"events": ["state"], "eof": True}, {"events": [], "eof": False}],
        }
        for protocol, transcripts in survived.items():
            for transcript in transcripts:
                with self.subTest(protocol=protocol, transcript=transcript), \
                        self.assertRaises(GateError):
                    upgrade_matrix.expect_ended(protocol, transcript, "a password change")

    def test_an_ordinary_session_that_survives_upstreams_end_fails(self):
        upgrade_matrix.expect_closed("pop3", {"lines": [], "eof": True}, "ordinary change")
        upgrade_matrix.expect_closed("imap", {"lines": ["* BYE gone"], "eof": True,
                                              "tag": "p2"}, "ordinary change")
        survived = {
            "imap": {"lines": ["p2 OK NOOP completed"], "eof": True, "tag": "p2"},
            "pop3": {"lines": ["+OK 1 120"], "eof": False},
            "sieve": {"lines": ["NO x"], "eof": False},
            "websocket": {"frames": ["StateChange"], "close": 1008, "eof": True},
            "eventsource": {"events": ["state"], "eof": True},
        }
        for protocol, transcript in survived.items():
            with self.subTest(protocol=protocol), self.assertRaises(GateError):
                upgrade_matrix.expect_closed(protocol, transcript, "ordinary change")

    def test_a_kept_session_must_be_served(self):
        upgrade_matrix.expect_kept("imap", {"lines": ["m9 OK NOOP completed"], "eof": False},
                                   "an unrelated vault write", tag="m9")
        for transcript in ({"lines": ["* BYE Account access changed"], "eof": True},
                           {"lines": [], "eof": False}):
            with self.subTest(transcript=transcript), self.assertRaises(GateError):
                upgrade_matrix.expect_kept("imap", transcript, "an unrelated vault write",
                                           tag="m9")


class FakeServer:
    url = "http://127.0.0.1:8080"
    public_origin = "https://localhost"


class PasskeyHelperControlTests(unittest.TestCase):
    """The passkey helper is required, and a missing or failing helper fails its step."""

    def test_a_missing_helper_is_refused(self):
        with tempfile.TemporaryDirectory() as raw:
            with self.assertRaises(GateError):
                upgrade_matrix.require_helper(Path(raw) / "absent")
            plain = Path(raw) / "plain"
            plain.write_text("not executable\n")
            with self.assertRaises(GateError):
                upgrade_matrix.require_helper(plain)

    def test_the_helper_controls_pass_when_both_are_refused(self):
        with tempfile.TemporaryDirectory() as raw:
            labels = upgrade_matrix.helper_controls(FakeServer(), Path(raw))
            self.assertEqual(len(labels), 2)

    def test_a_failing_helper_that_is_accepted_fails(self):
        succeeding = "#!/bin/sh\nprintf '%s' '{\"credential\":{\"k\":1}}'\n"
        with tempfile.TemporaryDirectory() as raw:
            with self.assertRaises(GateError):
                upgrade_matrix.helper_controls(FakeServer(), Path(raw), failing=succeeding)


class DomainServer(FakeServer):
    """A registry whose domains can be created once, as the server's `x:Domain/set` answers
    `notCreated` for a second create of the same name."""

    def __init__(self):
        self.domains, self.accounts = {}, []

    def domain(self, name):
        upgrade_store.expect(name not in self.domains, "JMAP x:Domain/set: notCreated")
        self.domains[name] = f"d{len(self.domains)}"
        return self.domains[name]

    def objects(self, kind):
        if kind == "Domain":
            return [{"id": id_, "name": name} for name, id_ in self.domains.items()]
        return [{"id": f"a{index}", "name": label, "domainId": domain}
                for index, (label, domain) in enumerate(self.accounts)]

    def account(self, domain, domain_name, label, key=False):
        self.accounts.append((label, domain))
        return f"{label}@{domain_name}", "password"


class SessionLimitedSmtp:
    """An SMTP server that answers 452 after ten messages in one session, the product's default
    per-session message limit (`MtaStageData.maxMessages`, else 10)."""
    sessions, limit = [], 10

    def __init__(self, *args, **kwargs):
        self.sent = 0
        SessionLimitedSmtp.sessions.append(self)

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False

    def login(self, *args):
        pass

    def sendmail(self, sender, recipients, raw):
        import smtplib
        self.sent += 1
        if self.sent > SessionLimitedSmtp.limit:
            raise smtplib.SMTPDataError(452, b"4.4.5 Maximum number of messages per session")
        return {}


class SubmitTests(unittest.TestCase):
    def test_many_messages_are_split_across_sessions(self):
        # The record run's third attempt at the review's fix wave: 300 fillers in one session
        # met the product's 452 per-session limit.
        SessionLimitedSmtp.sessions = []
        lane = type("Lane", (), {"server": type("S", (), {"smtp_port": 1})()})()
        with patch.object(upgrade_store.smtplib, "SMTP_SSL", SessionLimitedSmtp), \
                patch.object(upgrade_store, "tls_context", lambda: None):
            upgrade_store.submit(lane, ("a@b", "p"), "c@d", [b"m"] * 23, "fillers")
        self.assertEqual(sum(session.sent for session in SessionLimitedSmtp.sessions), 23)
        self.assertTrue(all(session.sent <= SessionLimitedSmtp.limit
                            for session in SessionLimitedSmtp.sessions))


class VacationAccountTests(unittest.TestCase):
    def test_a_second_group_of_accounts_reuses_the_domain(self):
        # The record run's first attempt at the review's fix wave failed here: the widened
        # vacation seed's second group created the vacation domain a second time.
        server = DomainServer()
        session = json.dumps({"primaryAccounts": {"urn:ietf:params:jmap:mail": "m"}}).encode()
        with patch.object(upgrade_store, "http", lambda *args, **kwargs: (200, session)), \
                patch.object(upgrade_store, "decode_id", lambda value: 1):
            users = {}
            first = upgrade_store.vacation_accounts(server, users, "v.test", {"v-on": (False, True)})
            second = upgrade_store.vacation_accounts(server, users, "v.test",
                                                     {"v-bulk-01": (False, False)})
        self.assertEqual(set(first), {"v-on"})
        self.assertEqual(set(second), {"v-bulk-01"})
        self.assertEqual(list(server.domains), ["v.test"])


class RoleServer(FakeServer):
    """A registry that answers only the default-role reads, and records every call."""
    imap_port, smtp_port = 1, 2

    def __init__(self, enabled):
        self.enabled = enabled
        self.calls = []

    def jmap(self, method, arguments):
        self.calls.append(method)
        if method == "x:Authentication/get":
            return {"list": [{"id": "singleton", "defaultUserRoleIds": {"b": True}}]}
        if method == "x:Role/get":
            return {"list": [{"id": "b", "enabledPermissions": dict(self.enabled)}]}
        raise AssertionError(f"unexpected call {method}")


class MaskedPermissionTests(unittest.TestCase):
    """The operator's masked-address step (CHANGELOG-fork.md, Default roles): without it the
    matrix fails at the masked-address positive control, naming the missing permissions."""

    def test_the_matrix_without_the_step_fails_naming_the_permissions(self):
        server = RoleServer({"authenticate": True, "sysMaskedEmailGet": True})
        with tempfile.TemporaryDirectory() as raw:
            helper = Path(raw) / "helper"
            helper.write_text("#!/bin/sh\nexit 3\n")
            helper.chmod(0o700)
            matrix = upgrade_matrix.Matrix(server, helper, raw, lambda line: None,
                                           lambda label, kind: "", 3, 4)
            with self.assertRaises(GateError) as caught:
                matrix.passkeys_and_masked()
        message = str(caught.exception)
        for name in upgrade_matrix.MASKED_PERMISSIONS[1:]:
            self.assertIn(name, message)
        self.assertNotIn("sysMaskedEmailGet", message)
        self.assertEqual(server.calls, ["x:Authentication/get", "x:Role/get"])
        self.assertEqual(matrix.rows, [])

    def test_the_step_satisfies_the_check(self):
        server = RoleServer({name: True for name in upgrade_matrix.MASKED_PERMISSIONS})
        upgrade_matrix.require_masked_permissions(server)
        self.assertEqual(upgrade_matrix.missing_masked_permissions(server), [])


# Part C: the delayed vacation conversion, the negative seed, rollback and its remedy.

def settings(subject="Away", enabled=True):
    return {"isEnabled": enabled, "fromDate": None, "toDate": "2030-01-01T00:00:00Z",
            "subject": subject, "textBody": "Away text.", "htmlBody": None}


def reply_row(phase, kind, replies, deliveries=2, enabled=True, responder="v-on"):
    return {"phase": phase, "responder": responder, "enabled": enabled, "sender": kind,
            "deliveries": deliveries, "replies": replies}


class SuppressionTests(unittest.TestCase):
    """CHANGELOG-fork.md (vacation, last paragraph) and Task 7's suppression record: an answered
    sender gets at most one more reply per rewrite (the lazy recompile, the conversion), a
    fresh sender exactly one, repeats none; a disabled responder never answers."""

    def test_the_allowance_passes(self):
        upgrade_vacation.suppression_verdict([
            reply_row("writer", "answered", 1), reply_row("recompile", "answered", 1, 3),
            reply_row("converted", "answered", 1), reply_row("converted", "answered", 0),
            reply_row("converted", "fresh", 1),
            reply_row("converted", "answered", 0, 1, enabled=False, responder="v-off")])

    def test_a_second_reply_to_an_answered_sender_fails(self):
        for phase in ("recompile", "converted"):
            with self.subTest(phase=phase), self.assertRaises(GateError):
                upgrade_vacation.suppression_verdict([reply_row(phase, "answered", 2, 3)])
        with self.assertRaises(GateError):
            upgrade_vacation.suppression_verdict([reply_row("writer", "answered", 2)])

    def test_a_fresh_sender_answered_twice_or_not_at_all_fails(self):
        for replies in (0, 2):
            with self.subTest(replies=replies), self.assertRaises(GateError):
                upgrade_vacation.suppression_verdict([reply_row("converted", "fresh", replies)])

    def test_a_disabled_responder_that_answers_fails(self):
        with self.assertRaises(GateError):
            upgrade_vacation.suppression_verdict([
                reply_row("converted", "fresh", 1, 1, enabled=False, responder="v-off")])

    def test_a_single_delivery_cannot_show_suppression(self):
        with self.assertRaises(GateError):
            upgrade_vacation.suppression_verdict([reply_row("converted", "fresh", 1, 1)])


CLEAN_CHECK = "legacy vacation check: accounts 9 candidates 4 converted 0 conflicts 0\n"


class ConversionOutputTests(unittest.TestCase):
    """The conversion prints counts, account and script ids and one of the thirteen fixed
    kinds, nothing else (CHANGELOG-fork.md, vacation step 1; Task 7's output rule)."""

    def test_receipts_and_summary_parse(self):
        text = ("WARN something else\n"
                "legacy vacation conflict: account 12 script 3 kind source_mismatch\n"
                "legacy vacation conflict: account 14 script 2 kind included_legacy\n"
                "legacy vacation check: accounts 9 candidates 4 converted 0 conflicts 2\n")
        summary, conflicts = upgrade_vacation.parse_conversion(text, "check")
        self.assertEqual(summary, {"accounts": 9, "candidates": 4, "converted": 0,
                                   "conflicts": 2})
        self.assertEqual(conflicts, [(12, 3, "source_mismatch"), (14, 2, "included_legacy")])
        text = ("legacy vacation conflict: account 15 script 1 kind reserved_name\n"
                "legacy vacation check: accounts 9 candidates 0 converted 0 conflicts 1\n")
        self.assertEqual(upgrade_vacation.parse_conversion(text, "check")[1],
                         [(15, 1, "reserved_name")])

    def test_the_kinds_are_the_conversions_own(self):
        source = (Path(__file__).resolve().parents[2] / "crates" / "email" / "src" / "sieve"
                  / "legacy_vacation.rs").read_text()
        body = source.split("pub fn as_str(self) -> &'static str {", 1)[1].split("\n    }\n", 1)[0]
        self.assertEqual(tuple(re.findall(r'=> "([a-z_]+)",', body)),
                         upgrade_vacation.CONFLICT_KINDS)

    def test_a_conflict_line_carrying_more_than_ids_and_a_kind_fails(self):
        summary = "legacy vacation check: accounts 9 candidates 4 converted 0 conflicts 1\n"
        for line in ("legacy vacation conflict: account 12 script 3 kind source_mismatch "
                     "subject Away\n",
                     "legacy vacation conflict: account 12 script 3 kind source_mismatch "
                     "from answered@vacation-remote.test\n",
                     "legacy vacation conflict: account 12 script 3 kind invented_kind\n",
                     "legacy vacation conflict: account 12 kind source_mismatch\n",
                     "legacy vacation note: account 12 holds a subject\n"):
            with self.subTest(line=line), self.assertRaises(GateError):
                upgrade_vacation.parse_conversion(line + summary, "check")

    def test_a_receipt_embedded_in_another_line_fails(self):
        text = ("2026-12-12T08:00:00Z ERROR legacy vacation conflict: account 12 script 3 "
                "kind source_mismatch\n" + CLEAN_CHECK)
        with self.assertRaises(GateError):
            upgrade_vacation.parse_conversion(text, "check")

    def test_a_count_that_does_not_match_its_receipts_fails(self):
        text = ("legacy vacation conflict: account 12 script 3 kind source_mismatch\n"
                + CLEAN_CHECK)
        with self.assertRaises(GateError):
            upgrade_vacation.parse_conversion(text, "check")

    def test_a_missing_or_other_mode_summary_fails(self):
        for text, mode in (("", "check"), (CLEAN_CHECK, "apply"), (CLEAN_CHECK * 2, "check")):
            with self.subTest(mode=mode), self.assertRaises(GateError):
                upgrade_vacation.parse_conversion(text, mode)


class LegacyFieldTests(unittest.TestCase):
    """The five settings and isEnabled read back after the conversion as the writer recorded
    them (CHANGELOG-fork.md, vacation step 3)."""

    def test_equal_settings_pass(self):
        recorded = {"v-on": settings(), "v-off": settings("Off", enabled=False)}
        upgrade_vacation.legacy_fields_verdict(recorded, json.loads(json.dumps(recorded)))

    def test_a_lost_legacy_field_fails(self):
        recorded = {"v-on": settings(), "v-off": settings("Off", enabled=False)}
        changes = (("v-on", "subject", None), ("v-on", "toDate", None),
                   ("v-off", "isEnabled", True), ("v-off", "textBody", ""))
        for label, field, value in changes:
            observed = json.loads(json.dumps(recorded))
            observed[label][field] = value
            with self.subTest(field=field), self.assertRaises(GateError):
                upgrade_vacation.legacy_fields_verdict(recorded, observed)
        observed = json.loads(json.dumps(recorded))
        del observed["v-off"]["htmlBody"]
        with self.assertRaises(GateError):
            upgrade_vacation.legacy_fields_verdict(recorded, observed)
        with self.assertRaises(GateError):
            upgrade_vacation.legacy_fields_verdict(recorded, {"v-on": settings()})


def negative_case():
    summary = {"accounts": 10, "candidates": 3, "converted": 0, "conflicts": 4}
    conflicts = [(20, 3, "reserved_name"), (21, 2, "source_mismatch"),
                 (22, 2, "included_legacy"), (24, 1, "reserved_name")]
    expected = {20: "reserved_name", 21: "source_mismatch", 22: "included_legacy",
                24: "reserved_name"}
    state = {label: {"scripts": [[2, "vacation", False, "b" + label]], "converted": False}
             for label in ("n-include-managed", "n-edited", "n-key-included", "n-control",
                           "n-reserved")}
    return summary, conflicts, expected, state


class NegativeSeedTests(unittest.TestCase):
    """A store holding any conflict is refused whole: every account, the clean control
    included, stays unconverted and unchanged (CHANGELOG-fork.md, vacation step 3)."""

    def test_a_refused_store_passes(self):
        summary, conflicts, expected, state = negative_case()
        upgrade_vacation.negative_verdict(summary, conflicts, expected, state,
                                          json.loads(json.dumps(state)))

    def test_a_negative_seed_that_converts_any_account_fails(self):
        summary, conflicts, expected, state = negative_case()
        with self.assertRaises(GateError):
            upgrade_vacation.negative_verdict(dict(summary, converted=1), conflicts, expected,
                                              state, state)
        after = json.loads(json.dumps(state))
        after["n-control"] = {"scripts": [[0, "managed", True, "bm"]], "converted": True}
        with self.assertRaises(GateError):
            upgrade_vacation.negative_verdict(summary, conflicts, expected, state, after)

    def test_a_missing_or_other_conflict_fails(self):
        summary, conflicts, expected, state = negative_case()
        with self.assertRaises(GateError):
            upgrade_vacation.negative_verdict(dict(summary, conflicts=2), conflicts[:2],
                                              expected, state, state)
        changed = conflicts[:2] + [(22, 2, "unsafe_include")] + conflicts[3:]
        with self.assertRaises(GateError):
            upgrade_vacation.negative_verdict(summary, changed, expected, state, state)
        # A user script named `managed` reported as `included_managed` (the kind before
        # external review F1) is another conflict.
        changed = [(20, 3, "included_managed")] + conflicts[1:]
        with self.assertRaises(GateError):
            upgrade_vacation.negative_verdict(summary, changed, expected, state, state)


def buffered_conn(data):
    """A `LineConn` reading `data` and then the peer's close, with no socket."""
    conn = object.__new__(upgrade_matrix.LineConn)
    conn.buffer, conn.closed = data, True
    return conn


class FakeSieve:
    """A ManageSieve session over a dict of scripts, recording each call in `calls`."""

    def __init__(self, calls, scripts, active, stale=False):
        self.calls, self.scripts_, self.active, self.stale = calls, scripts, active, stale

    def get(self, name):
        self.calls.append(("GETSCRIPT", name))
        return self.scripts_[name]

    def put(self, name, source):
        self.calls.append(("PUTSCRIPT", name))
        if name == "main" and self.stale:
            source += upgrade_store.INCLUDE_SCRIPT.format(name="managed")
        self.scripts_[name] = source

    def scripts(self):
        self.calls.append(("LISTSCRIPTS",))
        return [(name, name == self.active) for name in self.scripts_]

    def delete(self, name):
        self.calls.append(("DELETESCRIPT", name))
        del self.scripts_[name]

    def close(self):
        self.calls.append(("LOGOUT",))


class ReservedRemedyTests(unittest.TestCase):
    """External review S4: the negative lane resolves `reserved_name` by CHANGELOG-fork.md's
    copy-first procedure: copy, re-point the include, verify, delete the old script last."""

    def remedy(self, calls, stale=False, filed=1):
        name, mailbox, word = upgrade_store.RESERVED_FILING["n-reserved"]
        scripts = {name: upgrade_store.FILING_SCRIPT.format(word=word, mailbox=mailbox),
                   "main": upgrade_store.INCLUDE_SCRIPT.format(name="managed")}
        session = FakeSieve(calls, scripts, "main", stale)
        totals = iter([4, 4 + filed])
        run = type("Run", (), {"negative": {
            "record": {"vacation": {"ports": {"managesieve": 1, "lmtp": 2}}},
            "mailboxes": {"n-reserved": "box"}}})()
        with patch.object(upgrade_vacation, "SieveSession", lambda *_: session), \
                patch.object(upgrade_store, "mailbox_total", lambda *_: next(totals)), \
                patch.object(upgrade_store, "deliver",
                             lambda *_: calls.append(("DELIVER",))):
            upgrade_store.rename_reserved(run, None, None, {"n-reserved": ("u", "p")},
                                          "n-reserved")
        return name, scripts

    def test_the_steps_run_in_the_runbooks_order(self):
        calls = []
        name, scripts = self.remedy(calls)
        remedy = upgrade_store.RESERVED_REMEDY
        steps = [call for call in calls if call[0] != "GETSCRIPT" or call[1] == name][:4]
        self.assertEqual(steps, [("GETSCRIPT", name), ("PUTSCRIPT", remedy),
                                 ("PUTSCRIPT", "main"), ("LISTSCRIPTS",)])
        self.assertLess(calls.index(("DELIVER",)), calls.index(("DELETESCRIPT", name)))
        self.assertNotIn(("RENAMESCRIPT", name), calls)
        self.assertEqual(sorted(scripts), sorted(["main", remedy]))
        self.assertTrue(upgrade_vacation.includes_name(scripts["main"], remedy))

    def test_a_stale_include_or_an_unfiled_message_deletes_nothing(self):
        for stale, filed in ((True, 1), (False, 0)):
            calls = []
            with self.assertRaises(GateError):
                self.remedy(calls, stale=stale, filed=filed)
            self.assertFalse([call for call in calls if call[0] == "DELETESCRIPT"], calls)
            self.assertEqual(calls[-1], ("LOGOUT",))

    def test_getscript_reads_the_literal(self):
        conn = buffered_conn("{7}\r\nkeep;\u00e9\r\nOK\r\n".encode())
        self.assertEqual(upgrade_vacation.read_literal(conn, "get"), "keep;\u00e9")
        self.assertEqual(conn.until(["OK"], "get"), "OK")
        for data in (b'NO "no such script"\r\n', b"{9}\r\nkeep;\r\n",
                     b"{6}\r\nkeep;\xc3\r\nOK\r\n"):
            with self.assertRaises(GateError):
                upgrade_vacation.read_literal(buffered_conn(data), "get")

    def test_listscripts_lines(self):
        self.assertEqual(upgrade_vacation.script_entry('"main" ACTIVE', "l"), ("main", True))
        self.assertEqual(upgrade_vacation.script_entry('"a\\"b"', "l"), ('a"b', False))
        with self.assertRaises(GateError):
            upgrade_vacation.script_entry("{4}", "l")

    def test_includes_name(self):
        include = upgrade_store.INCLUDE_SCRIPT
        self.assertTrue(upgrade_vacation.includes_name(include.format(name="managed"),
                                                       "managed"))
        self.assertTrue(upgrade_vacation.includes_name(include.format(name="MaNaGeD"),
                                                       "managed"))
        self.assertFalse(upgrade_vacation.includes_name(include.format(name="filing-rules"),
                                                        "managed"))
        self.assertFalse(upgrade_vacation.includes_name(
            upgrade_store.FILING_SCRIPT.format(word="managed", mailbox="managed"), "managed"))


def rollback_case():
    expected = {"logins": ["o1@upgrade-store.test", "k1@upgrade-store.test"],
                "mail": {"o1": ["a", "b"]}, "keyed": {"k1": "c"}, "calendar": {"uid": "u1"},
                "vacation": {"v-on": settings()},
                "scripts": {"v-on": [[2, "vacation", True, "b1"]]}}
    rehearsal = {"change": {"mail": "x", "vacation": "v-on"},
                 "seen": {"mail": True, "vacation": True}}
    restored = dict(json.loads(json.dumps(expected)), started=True)
    return expected, rehearsal, restored


class RollbackTests(unittest.TestCase):
    """Rollback restores the untouched snapshot with the old binary: old logins, stable ids,
    contents, active selection and vacation settings, and no candidate-only change; a start
    alone proves nothing (the plan's Copy D)."""

    def test_a_restored_snapshot_passes(self):
        upgrade_vacation.rollback_verdict(*rollback_case())

    def test_a_rollback_with_the_candidate_only_change_present_fails(self):
        expected, rehearsal, restored = rollback_case()
        restored["mail"]["o1"].append("x")
        with self.assertRaises(GateError):
            upgrade_vacation.rollback_verdict(expected, rehearsal, restored)
        expected, rehearsal, restored = rollback_case()
        restored["vacation"]["v-on"]["subject"] = "Candidate change"
        with self.assertRaises(GateError):
            upgrade_vacation.rollback_verdict(expected, rehearsal, restored)

    def test_a_rollback_check_that_passes_on_a_bare_start_fails(self):
        expected, rehearsal, _ = rollback_case()
        with self.assertRaises(GateError):
            upgrade_vacation.rollback_verdict(expected, rehearsal, {"started": True})
        for section in ("logins", "mail", "keyed", "calendar", "vacation", "scripts"):
            _, _, restored = rollback_case()
            del restored[section]
            with self.subTest(section=section), self.assertRaises(GateError):
                upgrade_vacation.rollback_verdict(expected, rehearsal, restored)

    def test_a_change_never_seen_on_the_rehearsal_copy_fails(self):
        expected, rehearsal, restored = rollback_case()
        rehearsal["seen"]["mail"] = False
        with self.assertRaises(GateError):
            upgrade_vacation.rollback_verdict(expected, rehearsal, restored)


if __name__ == "__main__":
    unittest.main()


TERMS_REPORT = textwrap.dedent("""\
    upgrade-store-terms 1
    account index=email account=4 keys=120 inline=100 hashed=20
    account index=calendar account=4 keys=8 inline=8 hashed=0
    account index=contacts account=7 keys=3 inline=3 hashed=0
    token label=control-mail index=email account=4 keys=2
    token label=control-event index=calendar account=4 keys=1
    end keys=131 accounts=3 global=0 malformed=0
    """)


class TermIndexTests(unittest.TestCase):
    """The term-key report over the stopped store: key accounts hold no Email or Calendar
    term, the ordinary control holds some, the controls' tokens are there and no private
    marker's is (review A1)."""

    def verdict(self, text, keys=(7, 9), ordinary=(4,), required=("control-mail",
                                                                   "control-event")):
        return upgrade_store.terms_verdict(upgrade_store.parse_terms_report(text),
                                           LEAK_MARKERS, keys, ordinary, required)

    def test_a_clean_report_passes(self):
        summary = self.verdict(TERMS_REPORT)
        self.assertEqual(summary["ordinary"], {4: 120})
        self.assertEqual(summary["controls"], {"control-mail": 2, "control-event": 1})
        self.assertEqual(summary["keys"], 131)

    def test_a_key_accounts_email_or_calendar_term_fails(self):
        for index in ("email", "calendar"):
            text = TERMS_REPORT.replace(
                "token label=control-mail",
                f"account index={index} account=9 keys=1 inline=1 hashed=0\n"
                "token label=control-mail").replace("keys=131 accounts=3",
                                                    "keys=132 accounts=4")
            with self.subTest(index=index), self.assertRaises(GateError):
                self.verdict(text)

    def test_an_ordinary_control_without_email_terms_fails(self):
        with self.assertRaises(GateError):
            self.verdict(TERMS_REPORT, ordinary=(4, 5))

    def test_a_private_token_fails(self):
        text = TERMS_REPORT.replace(
            "end keys", "token label=private-mail index=email account=9 keys=1\nend keys")
        with self.assertRaises(GateError):
            self.verdict(text)

    def test_a_missing_control_token_fails(self):
        text = TERMS_REPORT.replace(
            "token label=control-event index=calendar account=4 keys=1\n", "")
        with self.assertRaises(GateError):
            self.verdict(text)

    def test_an_untokened_marker_fails(self):
        text = TERMS_REPORT.replace("upgrade-store-terms 1\n",
                                    "upgrade-store-terms 1\nuntokened label=private-event\n")
        with self.assertRaises(GateError):
            self.verdict(text)

    def test_malformed_term_reports_fail(self):
        for text in ("", TERMS_REPORT.replace("terms 1", "terms 2"),
                     TERMS_REPORT.replace("end keys=131", "end keys=130"),
                     TERMS_REPORT.replace("accounts=3", "accounts=2"),
                     TERMS_REPORT.replace("malformed=0", "malformed=1"),
                     TERMS_REPORT.replace("inline=100 hashed=20", "inline=100 hashed=19"),
                     TERMS_REPORT.replace("token label=control-mail",
                                          "token label=unknown"),
                     TERMS_REPORT + "extra\n"):
            with self.subTest(text=text), self.assertRaises(GateError):
                self.verdict(text)


class ReviewWaveTests(unittest.TestCase):
    """Task 11's review wave: the log positive control (A3), the raw pass's control in an
    SST file (A8), the failure line (A15), the binary digests (A16) and the copy digests
    (A17)."""

    def test_a_log_control_must_be_found_in_a_log(self):
        report = upgrade_store.parse_leak_report(LEAK_REPORT)
        summary = upgrade_store.leak_verdict(report, {"control-mail": 2}, LEAK_MARKERS,
                                             log_controls=("control-mail",))
        self.assertEqual(summary["log_controls"], {"control-mail": 2})
        with self.assertRaises(GateError):
            upgrade_store.leak_verdict(report, {}, LEAK_MARKERS,
                                       log_controls=("control-mail",))
        with self.assertRaises(GateError):
            upgrade_store.leak_verdict(report, {"control-mail": 1, "private-mail": 1},
                                       LEAK_MARKERS, log_controls=("control-mail",))

    def test_the_raw_pass_can_require_a_control_in_an_sst_file(self):
        report = upgrade_store.parse_raw_report(RAW_REPORT)
        summary = upgrade_store.raw_verdict(report, LEAK_MARKERS, sst_control=True)
        self.assertEqual(summary["kinds"], {"control-mail": ["sst"], "control-event": ["wal"]})
        moved = upgrade_store.parse_raw_report(RAW_REPORT.replace(
            "hit label=control-mail kind=sst", "hit label=control-mail kind=wal"))
        upgrade_store.raw_verdict(moved, LEAK_MARKERS)
        with self.assertRaises(GateError):
            upgrade_store.raw_verdict(moved, LEAK_MARKERS, sst_control=True)

    def test_every_exception_in_a_run_ends_in_a_failed_line(self):
        for error in (RuntimeError("boom"), AttributeError("x"), TypeError("y"),
                      IndexError("z"), GateError("gate")):
            with tempfile.TemporaryDirectory() as raw, self.subTest(error=repr(error)):
                run = upgrade_store.Run.__new__(upgrade_store.Run)
                run.lines, run.record, run.sink, run.servers = [], {}, None, []
                run.log = run.lines.append
                run.args = type("Args", (), {"log_dir": Path(raw).resolve() / "logs",
                                             "timeout": 60})

                def fail(error=error):
                    raise error
                run.prepare = fail
                run.retain = lambda logs: None
                run.cleanup = lambda: None
                status = upgrade_store.Run.run(run)
                self.assertNotEqual(status, 0)
                self.assertTrue(any(line.startswith("FAILED: ") for line in run.lines),
                                run.lines)

    def test_a_harness_exception_names_where_it_was_raised_without_its_message(self):
        # The record run's second attempt at the review's fix wave ended in "FAILED: KeyError
        # in the harness" with nothing to find it by; the line names the raising frame only.
        with tempfile.TemporaryDirectory() as raw:
            run = upgrade_store.Run.__new__(upgrade_store.Run)
            run.lines, run.record, run.sink, run.servers = [], {}, None, []
            run.log = run.lines.append
            run.args = type("Args", (), {"log_dir": Path(raw).resolve() / "logs",
                                         "timeout": 60})

            def missing_key():
                return {}["Secret-Password-1"]
            run.prepare = missing_key
            run.retain = lambda logs: None
            run.cleanup = lambda: None
            upgrade_store.Run.run(run)
        failed = [line for line in run.lines if line.startswith("FAILED: ")]
        self.assertEqual(len(failed), 1, run.lines)
        self.assertRegex(failed[0], r"^FAILED: KeyError in the harness at "
                                    r"test_upgrade_store\.py:\d+ \(missing_key\)$")
        self.assertNotIn("Secret", failed[0])

    def test_a_binary_changed_during_the_run_fails(self):
        with tempfile.TemporaryDirectory() as raw:
            path = Path(raw) / "bin"
            path.write_bytes(b"one")
            digest = upgrade_store.sha256_file(path)
            upgrade_store.expect_same_binary(path, digest, "writer")
            path.write_bytes(b"two")
            with self.assertRaises(GateError):
                upgrade_store.expect_same_binary(path, digest, "writer")


class ManifestLane:
    """A lane with one key account's recorded version 1 links (review A12)."""
    name = "gate"

    def __init__(self):
        self.record = {"accounts": {"K3": {"number": 9}},
                       "offline": {"K3": {"links": ["a" * 64, "b" * 64]}}}

    def number(self, target):
        return self.record["accounts"][target]["number"]


class VersionOneTests(unittest.TestCase):
    def test_the_v1_manifest_and_links_must_be_present_before_the_deletion(self):
        lane = ManifestLane()
        whole = {"field152": {9: 1}, "links": {9: {"a" * 64, "b" * 64, "c" * 64}}}
        upgrade_store.expect_version_one(lane, whole, "K3")
        for inspection in ({"field152": {}, "links": whole["links"]},
                           {"field152": {9: 2}, "links": whole["links"]},
                           {"field152": {9: 1}, "links": {9: {"a" * 64}}},
                           {"field152": {9: 1}, "links": {}}):
            with self.subTest(inspection=inspection), self.assertRaises(GateError):
                upgrade_store.expect_version_one(lane, inspection, "K3")


class CopyStoppedTests(unittest.TestCase):
    """A copy of a stopped lane store: the source's digest, independence (review A17)."""

    def make_source(self, base):
        source = base / "source"
        (source / "data").mkdir(parents=True)
        (source / "data" / "CURRENT").write_text("MANIFEST-000001\n")
        (source / "store.json").write_text(json.dumps(
            {"@type": "RocksDb", "path": str(source / "data")}))
        return source

    def test_a_copy_equal_to_its_source_passes(self):
        with tempfile.TemporaryDirectory() as raw:
            base = Path(raw).resolve()
            source = self.make_source(base)
            copy = upgrade_store.copy_stopped(source, base / "copy")
            self.assertEqual(json.loads((copy / "store.json").read_text())["path"],
                             str(copy / "data"))

    def test_a_copy_that_differs_from_its_source_fails(self):
        with tempfile.TemporaryDirectory() as raw:
            base = Path(raw).resolve()
            source = self.make_source(base)
            original = shutil.copytree

            def corrupt(src, dst, **kwargs):
                result = original(src, dst, **kwargs)
                (Path(dst) / "data" / "CURRENT").write_text("MANIFEST-000002\n")
                return result
            with mock_attr(upgrade_store, "shutil", Shim(copytree=corrupt)), \
                    self.assertRaises(GateError):
                upgrade_store.copy_stopped(source, base / "copy")

    def test_a_copy_sharing_a_file_with_its_source_fails(self):
        with tempfile.TemporaryDirectory() as raw:
            base = Path(raw).resolve()
            source = self.make_source(base)
            original = shutil.copytree

            def link(src, dst, **kwargs):
                result = original(src, dst, **kwargs)
                target = Path(dst) / "data" / "CURRENT"
                target.unlink()
                os.link(Path(src) / "data" / "CURRENT", target)
                return result
            with mock_attr(upgrade_store, "shutil", Shim(copytree=link)), \
                    self.assertRaises(GateError):
                upgrade_store.copy_stopped(source, base / "copy")


class Shim:
    """`shutil` with some functions replaced."""

    def __init__(self, **functions):
        self.functions = functions

    def __getattr__(self, name):
        return self.functions.get(name) or getattr(shutil, name)


@contextlib.contextmanager
def mock_attr(owner, name, value):
    previous = getattr(owner, name)
    setattr(owner, name, value)
    try:
        yield
    finally:
        setattr(owner, name, previous)


class FakeMatrixServer:
    def __init__(self, queue):
        self.admin = ("admin", "x")
        self.queue = queue

    def jmap(self, method, args):
        return {"ids": list(self.queue)}


class MdnSourceMatrix(upgrade_matrix.Matrix):
    """The MDN step with scripted answers (review A11). Each delivery adds a key-only message
    `e<n>`; the ordinary account holds the ids in `collide` (an Email id is the thread and
    document id within its account, so two fresh accounts can share one)."""

    def __init__(self, send, followups=(), keywords_after=None, state_after="s1", queue_after=(),
                 collide=()):
        self.server = FakeMatrixServer([])
        self.log = lambda line: None
        self.send, self.followups = send, list(followups)
        self.keywords_after, self.state_after = keywords_after, state_after
        self.queue_after = list(queue_after)
        self.collide, self.delivered, self.sent_for = set(collide), [], None

    def deliver(self, subject):
        self.delivered.append((f"e{len(self.delivered) + 1}", subject))

    def jmap_call(self, method, target, auth, using, **args):
        if method == "Email/get" and target == "key":
            if args["ids"] is None:
                return method, {"list": [{"id": number, "subject": subject, "keywords": {}}
                                         for number, subject in self.delivered]}
            return method, {"list": [{"id": number, "keywords": self.keywords_after or {}}
                                     for number in args["ids"]]}
        if method == "Email/get":
            if args["ids"]:
                found = [number for number in args["ids"] if number in self.collide]
                return method, {"list": [{"id": number} for number in found], "state": "s1",
                                "notFound": [number for number in args["ids"]
                                             if number not in self.collide]}
            return method, {"list": [], "state": self.state_after}
        if method == "Identity/get":
            return method, {"list": [{"id": "i1", "email": "plain@x"}]}
        raise AssertionError(method)

    def jmap_calls(self, auth, using, calls):
        self.server.queue = self.queue_after
        self.sent_for = calls[0][1]["send"]["k1"]["forEmailId"]
        return [("MDN/send", self.send, "mdn-send"), *self.followups]


class MatrixReviewTests(unittest.TestCase):
    NOT_FOUND = {"notSent": {"k1": {"type": "notFound", "description": "Email not found."}}}

    def run_step(self, matrix):
        with mock_attr(upgrade_matrix.time, "sleep", lambda seconds: None):
            matrix.mdn_inaccessible_source(matrix.deliver, "plain", ("plain@x", "p"), "key",
                                           ("k@x", "k"))

    def test_the_design_answer_passes(self):
        self.run_step(MdnSourceMatrix(self.NOT_FOUND))
        self.run_step(MdnSourceMatrix(self.NOT_FOUND, [("Email/set", {"notUpdated": {}},
                                                        "mdn-send")]))

    def test_a_key_id_the_ordinary_account_also_holds_is_not_the_source(self):
        # The record run at the review's fix wave: the shared message had the same id in both
        # fresh accounts, so the ordinary caller held it. The step delivers again and sends
        # for the first key-only id the ordinary account does not hold.
        matrix = MdnSourceMatrix(self.NOT_FOUND, collide={"e1", "e2"})
        self.run_step(matrix)
        self.assertEqual(matrix.sent_for, "e3")
        with self.assertRaises(GateError):
            self.run_step(MdnSourceMatrix(
                self.NOT_FOUND, collide={f"e{n}" for n in range(1, 20)}))

    def test_any_other_answer_or_side_effect_fails(self):
        for matrix in (
                MdnSourceMatrix({"sent": {"k1": {}}}),
                MdnSourceMatrix({"notSent": {"k1": {"type": "forbidden"}}}),
                MdnSourceMatrix({"notSent": {"k1": {"type": "notFound"}}}),
                MdnSourceMatrix(self.NOT_FOUND, [("Email/set", {"updated": {"e1": None}},
                                                  "mdn-send")]),
                MdnSourceMatrix(self.NOT_FOUND, keywords_after={"$mdnsent": True}),
                MdnSourceMatrix(self.NOT_FOUND, state_after="s2"),
                MdnSourceMatrix(self.NOT_FOUND, queue_after=["q1"])):
            with self.subTest(send=matrix.send), self.assertRaises(GateError):
                self.run_step(matrix)


class MixedMatrix(upgrade_matrix.Matrix):
    """The mixed-object step with scripted answers (review A11)."""

    def __init__(self, key_created=False, key_updated=False, renamed=False):
        self.server = FakeMatrixServer([])
        self.log = lambda line: None
        self.rows = []
        self.key_created, self.key_updated, self.renamed = key_created, key_updated, renamed
        self.masks = {"plain": [], "key": []}
        self.hours = {"plain": {}, "key": {"enable": False}}

    def account(self, name, password=True, permissions=None):
        return "plain", ("plain@x", "p")

    def enrolled(self, name):
        return "key", ("key@x", "k")

    def masked_rows(self, target):
        return sorted(self.masks[target])

    def settings(self, target, auth):
        return self.hours[target]

    def jmap_call(self, method, target, auth, using, **args):
        self.masks[target] = [m for m in self.masks[target] if m not in args["destroy"]]
        return method, {"destroyed": args["destroy"]}

    def jmap_calls(self, auth, using, calls):
        answers = []
        for method, args, call_id in calls:
            target = args["accountId"]
            if self.renamed:
                call_id = call_id + "-x"
            if method == "x:MaskedEmail/set":
                (creation,) = args["create"]
                if target == "plain" or self.key_created:
                    self.masks[target].append(f"{target}-mask")
                    answers.append((method, {"created": {creation: {"id": f"{target}-mask"}}},
                                    call_id))
                else:
                    answers.append((method, {"notCreated": {creation: {"type": "forbidden"}}},
                                    call_id))
            else:
                if target == "plain" or self.key_updated:
                    self.hours[target] = {"timeZone": "Europe/Lisbon"}
                    answers.append((method, {"updated": {"singleton": None}}, call_id))
                else:
                    answers.append((method, {"notUpdated": {"singleton": {
                        "type": "forbidden",
                        "description": upgrade_matrix.HOURS_REFUSAL}}}, call_id))
        return answers


class MixedObjectTests(unittest.TestCase):
    def test_the_design_answers_pass(self):
        matrix = MixedMatrix()
        matrix.mixed_objects()
        self.assertEqual(len(matrix.rows), 1)

    def test_a_key_object_served_fails(self):
        for matrix in (MixedMatrix(key_created=True), MixedMatrix(key_updated=True)):
            with self.subTest(created=matrix.key_created), self.assertRaises(GateError):
                matrix.mixed_objects()


class ConcurrentDeliveryTests(unittest.TestCase):
    """Delivery during a key account's first keyed rebuild (review A9). The design (line 183)
    keeps the unavailable answer while rebuilding and serves the new terms only once the
    relevant pass completes; it does not require the rebuild to outlast one request, so a
    served first answer passes, and whether the delivery overlapped the rebuild is recorded."""

    def test_the_design_sequence_passes(self):
        answers = [{"ids": None, "visible": False}, {"ids": None, "visible": True},
                   {"ids": [], "visible": False}, {"ids": ["m1"], "visible": True}]
        summary = upgrade_store.concurrent_verdict(answers, "m1", overlap=True)
        self.assertEqual(summary, {"answers": 4, "unavailable": 2, "unavailable_after": 1,
                                   "overlap": True})

    def test_a_rebuild_finished_within_the_first_request_passes(self):
        # The record run's fourth attempt at the review's fix wave: the first keyed query was
        # served at once, which the design allows.
        for first in ([], ["m1"]):
            with self.subTest(first=first):
                answers = [{"ids": first, "visible": False}, {"ids": ["m1"], "visible": True}]
                summary = upgrade_store.concurrent_verdict(answers, "m1", overlap=False)
                self.assertEqual(summary, {"answers": 2, "unavailable": 0,
                                           "unavailable_after": 0, "overlap": False})

    def test_wrong_or_missing_results_fail(self):
        for answers in (
                [{"ids": ["m1"], "visible": True}],
                [{"ids": None, "visible": False}, {"ids": [], "visible": True}],
                [{"ids": None, "visible": False}, {"ids": ["m2"], "visible": True}],
                [{"ids": None, "visible": False}, {"ids": ["m1", "m2"], "visible": True}],
                [{"ids": None, "visible": False}, {"ids": ["m9"], "visible": False}],
                [{"ids": ["m9"], "visible": False}, {"ids": ["m1"], "visible": True}],
                [{"ids": None, "visible": False}, {"ids": None, "visible": True}],
                []):
            with self.subTest(answers=answers), self.assertRaises(GateError):
                upgrade_store.concurrent_verdict(answers, "m1", overlap=True)


class DestroyingFixtureTests(unittest.TestCase):
    """The v1 Destroying marker's disposable fixture (review A2)."""

    HEAD = "c30546765697b9818a4a3db565da8628de2ce1738dea5ca6ddd24200e2e49de7"
    THREAD = "e172a7655f405ea602a31f4a5b66406d66c09f00fe604a9c6770a020b6dff2ea"

    def test_the_blob_path_is_the_filesystem_stores(self):
        # Pairs observed in a store the released writer wrote with depth 2.
        self.assertEqual(
            upgrade_store.fs_blob_path(Path("/b"), self.HEAD),
            Path("/b/c3/5/ymcum0sws12ydcskhw7wlwugfdpczyltrxvfzjw07jbabyxetxtq"))
        self.assertEqual(
            upgrade_store.fs_blob_path(
                Path("/b"), "76557dc259f42786728eb299bceeefdb01c9168cedc414c899b661b5729a9b43"),
            Path("/b/76/55/ozkx9qsz1qtym2uowkm9z9xp9ma2sfum0xcbjsezwzq9k2u7tnbq"))

    def inspection(self, kind="index", first=1, content=HEAD, links=(HEAD, THREAD)):
        return {"field152": {2: first}, "heads": {2: {"kind": kind, "content": content}},
                "links": {2: set(links)}}

    def test_the_index_before_the_reset(self):
        head, links = upgrade_store.expect_v1_index_head(self.inspection(), 2)
        self.assertEqual((head, links), (self.HEAD, {self.HEAD, self.THREAD}))
        for inspection in (self.inspection(first=2), self.inspection(kind="destroying"),
                           self.inspection(content=None), self.inspection(links=(self.THREAD,)),
                           {"field152": {}, "heads": {}, "links": {}}):
            with self.subTest(inspection=inspection), self.assertRaises(GateError):
                upgrade_store.expect_v1_index_head(inspection, 2)

    def test_the_marker_after_the_refused_read(self):
        links = {self.HEAD, self.THREAD}
        upgrade_store.expect_v1_marker(self.inspection(kind="destroying"), 2, self.HEAD, links)
        for inspection in (self.inspection(), self.inspection(kind="destroying", first=2),
                           self.inspection(kind="destroying", content=None),
                           self.inspection(kind="destroying", links=(self.HEAD,)),
                           {"field152": {}, "heads": {}, "links": {2: links}}):
            with self.subTest(inspection=inspection), self.assertRaises(GateError):
                upgrade_store.expect_v1_marker(inspection, 2, self.HEAD, links)

    def test_the_transient_read_error(self):
        retry = {"status": {"@type": "Retry", "attemptNumber": 1, "failureReason":
                            "Filesystem error (store.filesystem-error): reason = Permission "
                            "denied (os error 13), causedBy = x"}}
        self.assertTrue(upgrade_store.read_refused(retry))
        self.assertFalse(upgrade_store.read_refused({"status": {"@type": "Pending"}}))
        for task in ({"status": {"@type": "Failed", "failureReason": "store.filesystem-error "
                                 "Permission denied"}},
                     {"status": {"@type": "Retry", "failureReason": "store.assert-value-failed"}},
                     {"status": {"@type": "Stalled", "failureReason": "store.filesystem-error "
                                 "Permission denied"}}):
            with self.subTest(task=task), self.assertRaises(GateError):
                upgrade_store.read_refused(task)

    def test_the_cleared_account(self):
        upgrade_store.expect_cleared({"field152": {3: 1}, "links": {3: {self.HEAD}}}, 2)
        for inspection in ({"field152": {2: 1}, "links": {}},
                           {"field152": {}, "links": {2: {self.THREAD}}}):
            with self.subTest(inspection=inspection), self.assertRaises(GateError):
                upgrade_store.expect_cleared(inspection, 2)
