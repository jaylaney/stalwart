# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""Prove the direct upgrade of a 0.4.0-beta.1 store with both shipping binaries.

The released writer (OLD) seeds a fresh store through real protocols and is stopped; the
stopped store is sealed as the immutable seed and inspected offline. Each lane then opens its
own copy of the seed with the 1.2.3 candidate (NEW), one lane at a time, on the seed's own
listener ports, accounts and secrets. Part A of Task 11 implements the harness, the seed, the
offline inspector and the search lanes of the Task 6 specification (GATE, UNTOUCHED-V1 and the
search half of CUTOVER); later parts add seed steps (`SEED_STEPS`) and lanes (`LANES`).

Run with
    python3 -B tests/product/upgrade_store.py --old-binary OLD --candidate-binary NEW \\
        --passkey-client CLIENT --inspector INSPECTOR --log-dir NEW_DIRECTORY

It prints no credential, key or token, and the logs and evidence it keeps are redacted the
same way. Without expected digests and source the run is development evidence only.
"""
from __future__ import annotations

import argparse
import base64
import datetime
import hashlib
import imaplib
import json
import os
from pathlib import Path
import random
import re
import shutil
import signal
import smtplib
import stat
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.parse
import uuid

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent / "caldav_client"))
import fresh_store  # noqa: E402  (FreshServer, Gate, the protocol helpers)
from fresh_store import GateError, expect, http, tls_context  # noqa: E402
import runner  # noqa: E402  (process control, redaction, retained logs)
import upgrade_matrix  # noqa: E402  (part B2's control matrix)
import upgrade_passkey_masked  # noqa: E402  (Task 2's fixture origin)
import upgrade_vacation  # noqa: E402  (part C's sink, clients and checks)

PREFIX = "upgrade store: "
DOMAIN = "upgrade-store.test"
O1, K1, K2, K3 = "o1", "k1", "k2", "k3"
KEY_ACCOUNTS = (K1, K2, K3)
NEEDLE_FROM = "alerts@mx.migrationneedle.example"
NEEDLE_MESSAGE_ID = "<migrationneedle-7f3a@mx.migrationneedle.example>"
DECOY_FROM = "notices@decoy-relay.example"
PROBE = {"from": "migrationneedle"}
FULL = {"from": NEEDLE_FROM}
DECOY = {"from": DECOY_FROM}
JMAP_MAIL = ("urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail")
JMAP_REGISTRY = ("urn:ietf:params:jmap:core", "urn:stalwart:jmap")
UNAVAILABLE = "Search for this account is not available right now; try again shortly."
# encodify's STALWART base32 numeral alphabet (types::id::Id's text form).
ID_ALPHABET = "abcdefghijklmnopqrstuvwxyz792013"

WRITER = {"fork": "0.4.0-beta.1", "upstream": "v1.0.3",
          "upstream_commit": "8b32686532d34623e9ce8e1237cf2bed9554af38"}
CANDIDATE = {"fork": "0.5.0-beta.1", "upstream": "v1.2.3",
             "upstream_commit": "a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e"}
VERSION_LINE = re.compile(
    r"^Stalwart Server fork v(?P<fork>\S+) \(upstream (?P<upstream>v\S+) "
    r"(?P<upstream_commit>[0-9a-f]{40}); source (?P<source>[0-9a-f]{40}); "
    r"(?P<state>clean|dirty)\)$")
# The only environment a launch may add: the vacation conversion and the default-role
# update, each for one start; every other STALWART_* or ZA_* value is filtered out.
ALLOWED_FLAGS = {"STALWART_CONVERT_LEGACY_VACATION": ("check", "apply"),
                 "STALWART_UPDATE_ROLE_PERMISSIONS": ("true",)}
VACATION_SUMMARY = re.compile(
    r"^legacy vacation (?P<mode>check|apply): accounts (?P<accounts>\d+) candidates "
    r"(?P<candidates>\d+) converted (?P<converted>\d+) conflicts (?P<conflicts>\d+)$", re.M)
QUEUE_BUDGET = 10000
# `SearchIndex::to_u8` of the Email index (crates/store/src/write/key.rs).
EMAIL_INDEX = 0
INSPECTOR_FORMAT = "upgrade-store-inspector 1"
TERMINAL_TASK = ("Retry", "Failed", "Stalled")
DEFAULT_TIMEOUT = 4 * 60 * 60
STOP_TIMEOUT = 60


class HarnessError(GateError):
    """The harness, not the server, could not establish the run (it never passes)."""


# Identity of the two binaries.

def parse_identity(text):
    """The one line of `--version`: fork version, upstream tag and commit, source, state."""
    lines = text.splitlines()
    match = VERSION_LINE.match(lines[0]) if len(lines) == 1 else None
    expect(match is not None, "--version did not print one fork identity line")
    return match.groupdict()


def check_identity(identity, expected, role):
    for key in ("fork", "upstream", "upstream_commit"):
        expect(identity.get(key) == expected[key],
               f"the {role} binary is not {key} {expected[key]} (it reports {identity.get(key)})")
    expect(identity.get("state") == "clean", f"the {role} binary was built from a dirty tree")
    return dict(identity)


def expect_same_binary(path, digest, role):
    """The binary at `path` still has the digest recorded at the run's start."""
    expect(sha256_file(path) == digest,
           f"the {role} binary changed during the run (its SHA-256 differs)")


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as source:
        for chunk in iter(lambda: source.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def check_digest(actual, expected, label):
    if expected is not None:
        expect(actual.lower() == expected.lower(),
               f"{label}'s SHA-256 differs from the expected digest")
    return actual


def binary_identity(path, expected, role, expected_sha=None, expected_source=None):
    """Run `--version`, hash the executable and check both before any start."""
    path = Path(path)
    expect(path.is_file() and os.access(path, os.X_OK),
           f"the {role} binary does not exist or is not executable")
    try:
        result = subprocess.run([str(path), "--version"], capture_output=True, text=True,
                                timeout=60, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.SubprocessError) as error:
        raise GateError(f"the {role} binary's --version failed: {type(error).__name__}") from None
    expect(result.returncode == 0, f"the {role} binary's --version exited {result.returncode}")
    identity = check_identity(parse_identity(result.stdout), expected, role)
    if expected_source is not None:
        expect(identity.get("source") == expected_source,
               f"the {role} binary's source commit differs from the expected one")
    identity["sha256"] = check_digest(sha256_file(path), expected_sha, f"the {role} binary")
    identity["path"] = str(path.resolve())
    return identity


def check_pair(writer, candidate):
    """The writer and the candidate are two different executables."""
    expect(writer["sha256"].lower() != candidate["sha256"].lower(),
           "the writer and the candidate are the same executable")


def decode_id(text):
    """types::id::Id's text form to its integer."""
    expect(isinstance(text, str) and 0 < len(text) <= 13
           and all(char in ID_ALPHABET for char in text), "an id is not a base32 numeral")
    value = 0
    for char in text:
        value = value * 32 + ID_ALPHABET.index(char)
    return value


def encode_id(value):
    """An integer in types::id::Id's text form (encodify's numeral, no leading zero symbol)."""
    expect(type(value) is int and 0 <= value < 1 << 64, "an id is not a 64-bit integer")
    digits = [ID_ALPHABET[value % 32]]
    while value >= 32:
        value //= 32
        digits.append(ID_ALPHABET[value % 32])
    return "".join(reversed(digits))


def email_partition(account):
    """The id of an account's Email index queue partition: `QueuePartition::to_id`
    (crates/jmap/src/registry/mapping/index_queue.rs, the same in both releases) puts the
    index's code (`SearchIndex::to_u8`, Email 0) above the partition's 32 bits, and the
    Email index is partitioned by account id (`BatchBuilder::queue_document_index`)."""
    expect(type(account) is int and 0 <= account < 1 << 32,
           "an account id is not a 32-bit integer")
    return encode_id((EMAIL_INDEX << 32) | account)


# State roots, seed sealing, lane copies.

def tree_digest(root):
    """SHA-256 over every entry's relative path, kind and content (modes excluded)."""
    root = Path(root)
    digest = hashlib.sha256()
    for directory, dirs, files in os.walk(root, followlinks=False):
        dirs.sort()
        for name in sorted(dirs + files):
            path = Path(directory) / name
            relative = path.relative_to(root).as_posix()
            mode = os.lstat(path).st_mode
            if stat.S_ISLNK(mode):
                digest.update(b"L\0" + relative.encode() + b"\0"
                              + os.readlink(path).encode() + b"\0")
            elif stat.S_ISDIR(mode):
                digest.update(b"D\0" + relative.encode() + b"\0")
            elif stat.S_ISREG(mode):
                digest.update(b"F\0" + relative.encode() + b"\0"
                              + sha256_file(path).encode() + b"\0")
            else:
                digest.update(b"X\0" + relative.encode() + b"\0")
    return digest.hexdigest()


def walk_entries(root):
    for directory, dirs, files in os.walk(root, followlinks=False):
        for name in dirs + files:
            yield Path(directory) / name


def seal(root):
    """Make the seed read-only: no file or directory of it can be written by a lane."""
    for path in walk_entries(root):
        mode = os.lstat(path).st_mode
        if not stat.S_ISLNK(mode):
            os.chmod(path, stat.S_IMODE(mode) & ~0o222)
    os.chmod(root, stat.S_IMODE(os.lstat(root).st_mode) & ~0o222)


def unseal(root):
    """Writable again, only to remove the seed at the end of the run."""
    os.chmod(root, 0o700)
    for path in walk_entries(root):
        mode = os.lstat(path).st_mode
        if not stat.S_ISLNK(mode):
            os.chmod(path, stat.S_IMODE(mode) | 0o200)


def check_sealed(root):
    """Every entry of the seed is read-only and no entry is a link."""
    root = Path(root)
    for path in [root, *walk_entries(root)]:
        info = os.lstat(path)
        expect(not stat.S_ISLNK(info.st_mode), "the seed holds a symbolic link")
        expect(not info.st_mode & 0o222, "the seed is writable: "
               + path.relative_to(root).as_posix())


def check_independent(seed_root, lane_root):
    """A lane shares no inode with the seed, holds no hard link and no symbolic link."""
    check_sealed(seed_root)
    check_unshared(seed_root, lane_root)


def check_unshared(seed_root, lane_root):
    """`lane_root` shares no inode with `seed_root`, holds no hard link and no symbolic
    link."""
    seed = {(info.st_dev, info.st_ino) for info in
            (os.lstat(path) for path in walk_entries(seed_root))}
    lane_root = Path(lane_root)
    for path in walk_entries(lane_root):
        info = os.lstat(path)
        relative = path.relative_to(lane_root).as_posix()
        expect(not stat.S_ISLNK(info.st_mode), f"a lane holds a symbolic link: {relative}")
        expect((info.st_dev, info.st_ino) not in seed,
               f"a lane shares a file with the seed: {relative}")
        expect(stat.S_ISDIR(info.st_mode) or info.st_nlink == 1,
               f"a lane file has a hard link: {relative}")


def check_distinct_roots(roots):
    """State roots are distinct and none contains another."""
    resolved = [Path(os.path.realpath(root)) for root in roots]
    for index, one in enumerate(resolved):
        for other in resolved[index + 1:]:
            expect(one != other and not one.is_relative_to(other)
                   and not other.is_relative_to(one),
                   "two state or log roots are the same or nested")


def check_source(source_root, seed_root, sealed_digest):
    """A lane opens only the sealed seed, unchanged since it was sealed."""
    expect(os.path.realpath(source_root) == os.path.realpath(seed_root),
           "a lane may be opened only from the sealed seed, never from another copy")
    check_sealed(seed_root)
    expect(tree_digest(seed_root) == sealed_digest, "the seed changed since it was sealed")


def config_paths(value, key=""):
    """Every path-like string of a data-store JSON, with the key that holds it."""
    if isinstance(value, dict):
        for name, item in value.items():
            yield from config_paths(item, name)
    elif isinstance(value, list):
        for item in value:
            yield from config_paths(item, key)
    elif isinstance(value, str) and (value.startswith("/") or key.lower().endswith(
            ("path", "dir", "directory", "file"))):
        yield key, value


def rewrite_config(config, seed_root, lane_root):
    """The seed's data-store JSON with every absolute path moved into the lane."""
    seed_root = os.path.normpath(seed_root)

    def move(value, key=""):
        if isinstance(value, dict):
            return {name: move(item, name) for name, item in value.items()}
        if isinstance(value, list):
            return [move(item, key) for item in value]
        if [path for _, path in config_paths(value, key)]:
            expect(value.startswith("/"), f"the data-store setting {key} is a relative path")
            path = os.path.normpath(value)
            expect(path == seed_root or path.startswith(seed_root + os.sep),
                   f"the data-store setting {key} points outside the seed")
            return str(Path(lane_root) / os.path.relpath(path, seed_root))
        return value

    expect(isinstance(config, dict), "the data-store JSON is not an object")
    return move(config)


def check_config_paths(config, lane_root, seed_root):
    """Every path of a lane's data-store JSON is inside the lane and outside the seed."""
    lane = os.path.realpath(lane_root)
    seed = os.path.realpath(seed_root)
    for key, value in config_paths(config):
        expect(value.startswith("/"), f"the lane's data-store setting {key} is relative")
        real = os.path.realpath(value)
        expect(real == lane or real.startswith(lane + os.sep),
               f"the lane's data-store setting {key} escapes the lane")
        expect(not (real == seed or real.startswith(seed + os.sep)),
               f"the lane's data-store setting {key} names the seed")


# Files RocksDB and the server read back as configuration; the info log (LOG*) is written,
# never read, and the tables hold data.
CONFIG_FILES = re.compile(r"^(store\.json|OPTIONS-\d+|CURRENT|IDENTITY|.*\.(json|toml|conf))$")


def check_copied_paths(lane_root, seed_root):
    """No configuration file of the copy still names the seed's root."""
    needles = {os.fsencode(str(seed_root)), os.fsencode(os.path.realpath(seed_root))}
    lane_root = Path(lane_root)
    for path in walk_entries(lane_root):
        if path.is_file() and not path.is_symlink() and CONFIG_FILES.match(path.name):
            content = path.read_bytes()
            expect(not any(needle in content for needle in needles),
                   "a copied configuration file names the seed: "
                   + path.relative_to(lane_root).as_posix())


def copy_lane(source_root, seed_root, lane_root, sealed_digest):
    """Copy the sealed seed as a unit into a new lane root and point its config there."""
    check_source(source_root, seed_root, sealed_digest)
    lane_root = Path(lane_root)
    expect(not os.path.lexists(lane_root), "a lane root already exists")
    shutil.copytree(source_root, lane_root, symlinks=True, copy_function=shutil.copy2)
    for path in [lane_root, *walk_entries(lane_root)]:
        mode = os.lstat(path).st_mode
        if not stat.S_ISLNK(mode):
            os.chmod(path, stat.S_IMODE(mode) | 0o200)
    expect(tree_digest(lane_root) == sealed_digest, "a lane copy differs from the seed")
    config_path = lane_root / "store.json"
    config = json.loads(config_path.read_text())
    config = rewrite_config(config, Path(seed_root), lane_root)
    check_config_paths(config, lane_root, Path(seed_root))
    config_path.write_text(json.dumps(config))
    os.chmod(config_path, 0o600)
    check_copied_paths(lane_root, Path(seed_root))
    check_independent(seed_root, lane_root)
    return lane_root


# Launch environment and process control.

def check_flags(flags):
    """Only the conversion and default-role flags, with their allowed values."""
    for name, value in flags.items():
        expect(name in ALLOWED_FLAGS, f"a launch may not set {name}")
        expect(value in ALLOWED_FLAGS[name], f"{name} may not be {value!r}")


def launch_env(base, admin, public_url, flags):
    """The caller's environment without any STALWART_*, ZA_* or CONFIG_PATH value, plus the
    fixed server settings and this start's flags only."""
    check_flags(flags)
    env = {key: value for key, value in base.items()
           if not key.startswith(("STALWART_", "ZA_")) and key != "CONFIG_PATH"}
    env.update(flags)
    env.update(STALWART_RECOVERY_ADMIN=":".join(admin), STALWART_HOSTNAME="localhost",
               STALWART_PUBLIC_URL=public_url)
    return env


def vacation_outcome(text, mode):
    """The conversion's summary line of one start's output, when `mode` asked for one."""
    found = list(VACATION_SUMMARY.finditer(text))
    if mode is None:
        expect(not found and not re.search(r"^legacy vacation ", text, re.M),
               "a start without the conversion flag ran the conversion")
        return None
    expect(len(found) == 1 and found[0]["mode"] == mode,
           f"the {mode} start printed no conversion summary (the flag did not reach it)")
    return {key: int(value) for key, value in found[0].groupdict().items() if key != "mode"}


def check_role_update(before, after, updated):
    """Default roles keep the old permissions; the flagged start adds new ones."""
    expect(set(before) == set(after), "the set of roles changed")
    gained = []
    for role, permissions in before.items():
        lost = set(permissions) - set(after[role])
        expect(not lost, f"role {role} lost {len(lost)} permissions")
        gained.extend(sorted(set(after[role]) - set(permissions)))
    if updated:
        expect(gained, "no default role gained a permission (the role flag did not reach it)")
    else:
        expect(not gained, "a role gained permissions on a start without the role flag")
    return gained


class LaneServer(fresh_store.FreshServer):
    """A server on an existing store copy: the seed's ports, administrator and secrets.

    It never provisions; each start has its own log file outside the state root, and only
    the flags of that start reach the process. Copies reuse the seed's ports, so their
    starts are serialized: a launch is refused while another server of the run holds any of
    its ports, and a server releases them when its process has ended (`close_log`).
    """

    # Port -> the running server of this process that holds it.
    HELD = {}

    def __init__(self, binary, state_root, record, admin, redactor, log_dir, label,
                 role="candidate"):
        self.binary = str(Path(binary).resolve())
        self.role = role
        self.directory = Path(state_root)
        self.child = None
        self.redactor = redactor
        self.admin = admin
        self.http_port = record["ports"]["http"]
        self.imap_port = record["ports"]["imap"]
        self.smtp_port = record["ports"]["smtp"]
        self.url = f"http://127.0.0.1:{self.http_port}"
        self.public_origin = self.url
        self.config = self.directory / "store.json"
        self.log_dir = Path(log_dir)
        self.label = label
        self.starts = []
        self.log = None
        self.account_id = None

    def open_log(self):
        number = len(self.starts) + 1
        path = self.log_dir / f"{self.label}-start{number:02d}.log"
        log = open(path, "xb")
        os.chmod(path, 0o600)
        return number, path, log

    def launch(self, flags):
        check_flags(flags)
        expect(self.child is None, f"{self.label}: a server is already running")
        ports = (self.http_port, self.imap_port, self.smtp_port)
        holders = sorted({LaneServer.HELD[port].label for port in ports
                          if port in LaneServer.HELD})
        expect(not holders, f"{self.label}: its ports are held by the running server "
               f"{', '.join(holders)}; copies that reuse ports start one at a time")
        number, path, log = self.open_log()
        env = launch_env(os.environ, self.admin, self.public_origin, flags)
        for port in ports:
            LaneServer.HELD[port] = self
        self.log = log
        self.child = subprocess.Popen([self.binary, "--config", str(self.config)], env=env,
                                      cwd=self.directory, stdout=log,
                                      stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
        start = {"number": number, "log": path, "flags": dict(flags), "pid": self.child.pid}
        self.starts.append(start)
        return start

    def start(self, recovery=False, flags=None, ready_timeout=120):
        expect(not recovery, f"{self.label}: a lane never starts in recovery mode")
        start = self.launch(dict(flags or {}))
        deadline = time.monotonic() + ready_timeout
        while time.monotonic() < deadline:
            status = self.child.poll()
            if status is not None:
                self.child = None
                self.close_log()
                raise GateError(f"{self.label}: the server exited before readiness "
                                f"(status {status})")
            try:
                session = self.request("/jmap/session")
                self.account_id = runner.response_string(
                    session.get("primaryAccounts"), "urn:stalwart:jmap", "JMAP session")
                return start
            except (RuntimeError, OSError):
                time.sleep(0.2)
        raise GateError(f"{self.label}: the server did not become ready within "
                        f"{ready_timeout} seconds")

    def preflight(self, flags, timeout=300):
        """A start that must exit by itself (vacation `check`): its status and output.

        Never a readiness probe; a preflight that is still running at the bound fails.
        """
        start = self.launch(dict(flags))
        try:
            status = self.child.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            runner.stop_child(self.child)
            self.child = None
            self.close_log()
            raise GateError(f"{self.label}: the preflight did not exit within {timeout} "
                            "seconds") from None
        self.child = None
        self.close_log()
        return status, Path(start["log"]).read_text(errors="replace")

    def interrupt(self, flags, delay):
        """A start killed (SIGKILL, by its own pid) `delay` seconds after launch, or as soon
        as its output holds `delay` when it is a string: the crash of a start in progress.
        Returns the start and the seconds it ran."""
        start = self.launch(dict(flags))
        started = time.monotonic()
        try:
            if isinstance(delay, str):
                path = Path(start["log"])
                while delay not in path.read_text(errors="replace"):
                    expect(self.child.poll() is None and time.monotonic() - started < 300,
                           f"{self.label}: the start ended or ran on without printing its "
                           "summary")
                    time.sleep(0.002)
            else:
                time.sleep(delay)
            elapsed = time.monotonic() - started
            if self.child.poll() is None:
                self.child.kill()
            start["status"] = self.child.wait(timeout=30)
        finally:
            self.child = None
            self.close_log()
        return start, elapsed

    def stop_clean(self, timeout=STOP_TIMEOUT):
        child, self.child = self.child, None
        if child is None or child.poll() is not None:
            self.close_log()
            raise GateError(f"{self.label}: the server was not running when it was to be "
                            "stopped")
        child.send_signal(signal.SIGTERM)
        try:
            status = child.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=30)
            self.close_log()
            raise GateError(f"{self.label}: the server did not stop within {timeout} seconds "
                            f"and was killed (pid {child.pid})") from None
        self.close_log()
        if status != 0:
            raise GateError(f"{self.label}: the server exited with status {status} when "
                            "stopped")

    def close_log(self):
        # Every way a start ends passes here once its process is gone (or was never there).
        for port in (self.http_port, self.imap_port, self.smtp_port):
            if LaneServer.HELD.get(port) is self and self.child is None:
                del LaneServer.HELD[port]
        if self.log is not None:
            self.log.close()
            self.log = None

    def close(self):
        try:
            runner.stop_child(self.child)
        finally:
            self.child = None
            self.close_log()

    def start_output(self, start):
        return Path(start["log"]).read_text(errors="replace")


# Registry checkers: reindex tasks, the index queue and its final total.

class Registry:
    """Admin calls to the registry, each recorded; method errors are returned, not raised."""

    def __init__(self, server, evidence, step):
        self.server = server
        self.evidence = evidence
        self.step = step

    def __call__(self, method, arguments):
        body = {"using": list(JMAP_REGISTRY),
                "methodCalls": [[method, {"accountId": self.server.account_id, **arguments},
                                 "0"]]}
        status, raw = http(self.server.url + "/jmap/", "POST", json.dumps(body),
                           {"Content-Type": "application/json"}, self.server.admin, timeout=60)
        expect(status == 200, f"{method} answered HTTP {status}")
        reply = parse_reply(raw, method)
        self.evidence.record(self.step, "registry", method, arguments, reply)
        return reply


def parse_reply(raw, method):
    try:
        response = json.loads(raw)
    except ValueError:
        raise GateError(f"{method} returned invalid JSON") from None
    replies = response.get("methodResponses") if isinstance(response, dict) else None
    expect(isinstance(replies, list) and len(replies) == 1 and isinstance(replies[0], list)
           and len(replies[0]) == 3 and isinstance(replies[0][1], dict),
           f"{method} returned an invalid response")
    return replies[0][0], replies[0][1]


def rfc3339(moment):
    return moment.astimezone(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_time(value):
    expect(isinstance(value, str), "a task's due time is not a string")
    try:
        moment = datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        raise GateError("a task's due time is not RFC 3339") from None
    expect(moment.tzinfo is not None, "a task's due time has no zone")
    return moment


def utcnow():
    return datetime.datetime.now(datetime.timezone.utc)


def answered(name, result, method):
    """A method's reply, or a gate failure naming its error type."""
    expect(name != "error", f"{method} answered error {result.get('type')}")
    expect(name == method, f"{method} answered {name}")
    return result


def dump(value):
    return json.dumps(value, sort_keys=True)


def create_reindex_tasks(call, targets, hold, clock=utcnow):
    """One reindex task per target account, due `hold` seconds from now: {target: task id}."""
    due = rfc3339(clock() + datetime.timedelta(seconds=hold))
    create = {target: {"@type": "AccountMaintenance", "accountId": account,
                       "maintenanceType": "reindex",
                       "status": {"@type": "Pending", "due": due}}
              for target, account in targets.items()}
    result = answered(*call("x:Task/set", {"create": create}), "x:Task/set")
    refused = result.get("notCreated") or {}
    expect(not refused, "x:Task/set did not create the reindex task of "
           + ", ".join(f"{target} ({(error or {}).get('type')})"
                       for target, error in sorted(refused.items())))
    created = result.get("created")
    expect(isinstance(created, dict), "x:Task/set returned no created map")
    tasks = {}
    for target in targets:
        task_id = (created.get(target) or {}).get("id")
        expect(isinstance(task_id, str) and task_id, f"x:Task/set returned no id for {target}")
        tasks[target] = task_id
    return tasks, due


def check_seen(call, tasks, accounts, clock=utcnow, due=None):
    """Every recorded task is returned, pending, of its type and account, due later.

    A due time the clock passed before the read is the harness's own error: the window was
    too short to observe the tasks before they ran.
    """
    before = clock()
    if due is not None and parse_time(due) <= before:
        raise HarnessError("hold window too short: the tasks fell due before they were read")
    result = answered(*call("x:Task/get", {"ids": sorted(tasks.values())}), "x:Task/get")
    listed = {task.get("id"): task for task in result.get("list") or []
              if isinstance(task, dict)}
    for target, task_id in sorted(tasks.items()):
        task = listed.get(task_id)
        expect(task is not None, f"reindex task {task_id} of {target} not seen")
        status = task.get("status") if isinstance(task.get("status"), dict) else {}
        expect(task.get("@type") == "AccountMaintenance"
               and task.get("accountId") == accounts[target]
               and task.get("maintenanceType") == "reindex"
               and status.get("@type") == "Pending",
               f"reindex task {task_id} of {target} is not the pending reindex of its "
               f"account: {dump(task)}")
        if parse_time(status.get("due")) <= before:
            raise HarnessError(f"hold window too short: task {task_id} fell due before it "
                               "was read")


def wait_retired(call, tasks, bound, sleep=time.sleep, clock=time.monotonic):
    """Until every recorded task answers notFound; a terminal or late task fails."""
    started = clock()
    pending = set(tasks.values())
    polls = 0
    while True:
        polls += 1
        result = answered(*call("x:Task/get", {"ids": sorted(pending)}), "x:Task/get")
        listed = {task.get("id"): task for task in result.get("list") or []
                  if isinstance(task, dict)}
        gone = set(result.get("notFound") or [])
        expect(pending <= set(listed) | gone, "x:Task/get omitted a requested task")
        for task_id, task in sorted(listed.items()):
            kind = (task.get("status") or {}).get("@type")
            expect(kind not in TERMINAL_TASK,
                   f"reindex task {task_id} entered {kind}: {dump(task)}")
        pending -= gone
        if not pending:
            return polls
        expect(clock() - started < bound, f"reindex tasks still present after {bound} "
               "seconds: " + ", ".join(f"{task_id} {dump(listed[task_id].get('status'))}"
                                       for task_id in sorted(pending)))
        sleep(1)


def queue_entry(entry, ids):
    expect(isinstance(entry, dict) and entry.get("id") in ids
           and entry.get("index") in (None, "email")
           and isinstance(entry.get("status"), dict),
           "x:IndexQueueStatus/get returned a malformed entry")
    for key in ("queuedUpdates", "queuedDeletions"):
        value = entry.get(key)
        expect(type(value) is int and value >= 0,
               f"x:IndexQueueStatus/get returned a malformed {key}")
    return entry


def queue_counts(call, ids, page_size):
    """x:IndexQueueStatus/get in batches of at most P ids, split until counts are exact.

    The server stops counting at one budget per request, so a batch whose counts reach it is
    split, and a single partition that reaches it alone cannot be counted exactly.
    """
    found, missing = [], []
    batches = [list(ids[start:start + page_size]) for start in range(0, len(ids), page_size)]
    while batches:
        batch = batches.pop(0)
        result = answered(*call("x:IndexQueueStatus/get", {"ids": batch}),
                          "x:IndexQueueStatus/get")
        entries = [queue_entry(entry, batch) for entry in result.get("list") or []]
        absent = result.get("notFound") or []
        expect(isinstance(absent, list) and set(batch) == {e["id"] for e in entries} | set(absent),
               "x:IndexQueueStatus/get did not answer every requested id")
        total = sum(e["queuedUpdates"] + e["queuedDeletions"] for e in entries)
        if total >= QUEUE_BUDGET:
            expect(len(batch) > 1, f"partition {batch[0]}'s queued count reaches the "
                   f"{QUEUE_BUDGET} budget and cannot be made exact")
            half = len(batch) // 2
            batches[:0] = [batch[:half], batch[half:]]
            continue
        found.extend(entries)
        missing.extend(absent)
    return {"list": found, "notFound": missing}


def partition_reads(call, partitions):
    """x:IndexQueueStatus/get of each partition alone, one id per request (external review F6).

    The listing and the query read only the partitions' control keys, which a worker's flush
    can clear while a batch the reindex committed after its last read is still queued
    (`process_items`, crates/services/src/index_queue/index.rs); an explicit id is answered
    by counting the partition's queued items, so it is `notFound` only when none is queued and
    no status is stored. One id per request keeps each count within the server's budget.
    """
    expect(isinstance(partitions, (list, tuple)) and partitions,
           "no partition to read directly")
    found, missing = [], []
    for partition_id in partitions:
        result = answered(*call("x:IndexQueueStatus/get", {"ids": [partition_id]}),
                          "x:IndexQueueStatus/get")
        entries = [queue_entry(entry, [partition_id]) for entry in result.get("list") or []]
        absent = result.get("notFound") or []
        expect(isinstance(absent, list) and len(entries) + len(absent) == 1
               and {e["id"] for e in entries} | set(absent) == {partition_id},
               f"x:IndexQueueStatus/get did not answer partition {partition_id} alone")
        found.extend(entries)
        missing.extend(absent)
    return {"list": found, "notFound": missing}


def queue_left(entries):
    """The listed partitions' counts and statuses; a failed partition fails."""
    for entry in entries:
        if entry["status"].get("@type") == "Failed":
            raise GateError(f"index partition {entry['id']} of account "
                            f"{entry.get('partition')} failed: {dump(entry)}")
    return [{"id": e["id"], "partition": e.get("partition"),
             "queuedUpdates": e["queuedUpdates"], "queuedDeletions": e["queuedDeletions"],
             "status": e["status"].get("@type")} for e in entries]


def queue_ids(call, page_size, limit=100000):
    """Every id of the Email index queue, paged by position until a short page."""
    ids, position = [], 0
    while True:
        result = answered(*call("x:IndexQueueStatus/query", {
            "filter": {"index": "email"}, "sort": [{"property": "id"}],
            "position": position, "limit": page_size}), "x:IndexQueueStatus/query")
        page = result.get("ids")
        expect(isinstance(page, list) and all(isinstance(i, str) for i in page)
               and len(page) <= page_size, "x:IndexQueueStatus/query returned a malformed page")
        ids.extend(page)
        expect(len(ids) <= limit, "the index queue listing did not end")
        if len(page) < page_size:
            return ids
        position += len(page)


def drain_index_queue(call, partitions, page_size, bound_rounds, bound_seconds,
                      sleep=time.sleep, clock=time.monotonic):
    """Page the Email index queue until a round collects no ids and a direct read of each of
    `partitions` (the reindexed accounts' Email partitions) answers `notFound`; a failed
    partition fails.

    Every round reads every page and every listed status; any id left (running, queued,
    changed or gone between query and get), or a partition the direct reads still find, is
    another round, up to the bounds.
    """
    started = clock()
    transcript = []
    rounds = 0
    while True:
        rounds += 1
        ids = queue_ids(call, page_size)
        if not ids:
            direct = partition_reads(call, partitions)
            left = queue_left(direct["list"])
            transcript.append({"round": rounds, "ids": [], "direct": len(partitions),
                               "left": left})
            if not left:
                return {"rounds": rounds, "transcript": transcript}
            expect(rounds < bound_rounds and clock() - started < bound_seconds,
                   f"the Email index queue did not drain in {rounds} rounds; the last round "
                   f"listed no partition, but the direct reads found {dump(left)}")
            sleep(1)
            continue
        counts = queue_counts(call, ids, page_size)
        left = queue_left(counts["list"])
        transcript.append({"round": rounds, "ids": ids, "left": left,
                           "notFound": counts["notFound"]})
        expect(rounds < bound_rounds and clock() - started < bound_seconds,
               f"the Email index queue did not drain in {rounds} rounds; the last round "
               f"listed {dump(left)} and {len(counts['notFound'])} vanished ids")
        sleep(1)


def final_total_check(call, partitions):
    """A fresh calculateTotal query must answer an integer total 0 and no ids, and a direct
    read of each of `partitions` must answer `notFound` (external review F6)."""
    result = answered(*call("x:IndexQueueStatus/query", {
        "filter": {"index": "email"}, "sort": [{"property": "id"}], "calculateTotal": True}),
        "x:IndexQueueStatus/query")
    total = result.get("total")
    ids = result.get("ids")
    expect(type(total) is int, "the final index queue query returned no integer total")
    expect(isinstance(ids, list), "the final index queue query returned no ids")
    expect(total == 0 and not ids,
           f"the final index queue query answered total {total} with {len(ids)} ids")
    found = partition_reads(call, partitions)["list"]
    expect(not found, "after the final index queue query answered total 0, the direct reads "
           f"found {dump(queue_left(found))}")


def server_call(server):
    """A server's admin JMAP call in the registry checkers' form: (method name, result)."""
    return lambda method, arguments: (method, server.jmap(method, arguments))


def account_partitions(server):
    """The Email partition of every account the server lists."""
    accounts = server.objects("Account")
    expect(accounts, "the server lists no account")
    return sorted({email_partition(decode_id(account["id"])) for account in accounts})


def target_partitions(record, targets):
    return [email_partition(account_record(record, target)["number"]) for target in targets]


FIXTURE = {
    "ports": ("http", "imap", "smtp"),
    "o1": ("needle", "decoy", "needle_uid", "decoy_uid", "probe_old"),
}


def account_record(record, target):
    """An account of Task 6's fixture, one of the shared base that Copy B adds, or one of
    part C's vacation fixture."""
    if target in record.get("accounts", {}):
        return record["accounts"][target]
    if target in record.get("vacation", {}).get("accounts", {}):
        return record["vacation"]["accounts"][target]
    return record["production"]["accounts"][target]


def validate_fixture(record):
    """The recorded fixture holds every id, state and link set the lanes compare with."""
    def need(container, key, where):
        expect(isinstance(container, dict) and key in container and container[key] is not None,
               f"the seed's record lacks {where}{key}")
        return container[key]

    accounts = need(record, "accounts", "")
    for target in (O1, *KEY_ACCOUNTS):
        account = need(accounts, target, "accounts.")
        for key in ("address", "registry", "mail", "number", "key"):
            need(account, key, f"accounts.{target}.")
        expect(type(account["number"]) is int, f"accounts.{target}.number is not an integer")
    for section, keys in FIXTURE.items():
        values = need(record, section, "")
        for key in keys:
            need(values, key, f"{section}.")
    # The writer's probe is an observation, never a condition: the internal search store
    # already split an address into its labels (Task 11 part A's premise correction).
    probe_old = record["o1"]["probe_old"]
    expect(isinstance(probe_old, list) and all(isinstance(item, str) for item in probe_old),
           "the seed's record holds a malformed writer probe")
    keys = need(record, "keys", "")
    for target in KEY_ACCOUNTS:
        entry = need(keys, target, "keys.")
        for key in ("needle", "decoy", "email_state", "query_state"):
            need(entry, key, f"keys.{target}.")
    expect(need(record, "roles", ""), "the seed's record holds no default role")
    need(record, "base", "")


def verdict(record, failed):
    """The run's exit status and outcome word."""
    if failed:
        return 1, "FAILED"
    return 0, "PASSED"


def quiesced(queued, indexes, tasks, now, direct=()):
    """No queued message, no index work, no task due now; a failed task fails. `direct` holds
    the partitions an explicit read still found (external review F6): each is index work, and
    a Failed one fails whether or not mail is queued (F6's follow-up)."""
    expect(isinstance(queued, list) and isinstance(indexes, list) and isinstance(tasks, list)
           and isinstance(direct, (list, tuple)), "a quiescence listing is malformed")
    left = queue_left(direct)
    quiet = not queued and not left
    for entry in indexes:
        expect(entry.get("status", {}).get("@type") != "Failed",
               f"index partition {entry.get('id')} failed: {dump(entry)}")
        if entry.get("queuedUpdates") or entry.get("queuedDeletions"):
            quiet = False
    moment = parse_time(now)
    for task in tasks:
        status = task.get("status") if isinstance(task.get("status"), dict) else {}
        kind = status.get("@type")
        expect(kind not in ("Failed", "Stalled"),
               f"task {task.get('id')} ({task.get('@type')}) is {kind}")
        due = status.get("due", task.get("due"))
        if kind != "Pending" or due is None or parse_time(due) <= moment:
            quiet = False
    return quiet


# Offline inspection.

INSPECT_FIELD = re.compile(r"^field152 account=(\d+) len=(\d+) first=([0-9a-f]{2}|none)$")
INSPECT_LINK = re.compile(r"^link account=(\d+) hash=([0-9a-f]{64})$")
INSPECT_END = re.compile(r"^end field152=(\d+) links=(\d+)$")
INSPECT_HEAD = re.compile(r"^head account=(\d+) kind=(01|02) content=([0-9a-f]{64}|none)$")


def parse_inspection(text):
    """The inspector's report: {account: first byte or None} and {account: set of hashes}."""
    lines = text.split("\n")
    expect(len(lines) >= 3 and lines[-1] == "" and lines[0] == INSPECTOR_FORMAT,
           "the inspector's report is not in its format")
    end = INSPECT_END.match(lines[-2])
    expect(end is not None, "the inspector's report has no trailer")
    field152, links, heads, link_count = {}, {}, {}, 0
    for line in lines[1:-2]:
        if match := INSPECT_FIELD.match(line):
            account, length, first = int(match[1]), int(match[2]), match[3]
            expect(account not in field152, f"the inspector reported account {account} twice")
            expect((first == "none") == (length == 0), "the inspector's length and byte differ")
            field152[account] = None if first == "none" else int(first, 16)
        elif match := INSPECT_HEAD.match(line):
            account = int(match[1])
            expect(account in field152 and account not in heads,
                   "the inspector reported a manifest head out of place")
            heads[account] = {"kind": "index" if match[2] == "01" else "destroying",
                              "content": None if match[3] == "none" else match[3]}
        elif match := INSPECT_LINK.match(line):
            hashes = links.setdefault(int(match[1]), set())
            expect(match[2] not in hashes, "the inspector reported a link twice")
            hashes.add(match[2])
            link_count += 1
        else:
            raise GateError("the inspector's report holds an unknown line")
    expect((len(field152), link_count) == (int(end[1]), int(end[2])),
           "the inspector's trailer does not match its lines")
    return {"field152": field152, "links": links, "heads": heads}


class Inspector:
    def __init__(self, path, scratch_root):
        self.path = Path(path).resolve()
        self.scratch_root = Path(scratch_root)
        expect(self.path.is_file() and os.access(self.path, os.X_OK),
               "the inspector does not exist or is not executable")
        self.runs = 0

    def inspect(self, state_root, running):
        expect(not running, "an inspection was requested while a server runs on the copy")
        self.runs += 1
        scratch = self.scratch_root / f"inspect-{self.runs:02d}"
        scratch.mkdir(mode=0o700)
        try:
            result = subprocess.run([str(self.path), "--db", str(Path(state_root) / "data"),
                                     "--scratch", str(scratch)], capture_output=True,
                                    text=True, timeout=300, stdin=subprocess.DEVNULL)
        except (OSError, subprocess.SubprocessError) as error:
            raise GateError(f"the inspector failed: {type(error).__name__}") from None
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
        expect(result.returncode == 0,
               f"the inspector exited {result.returncode}: {result.stderr.strip()[:200]}")
        return parse_inspection(result.stdout), result.stdout

    def run_mode(self, mode, state_root, running, extra=()):
        expect(not running, "an inspection was requested while a server runs on the copy")
        self.runs += 1
        scratch = self.scratch_root / f"{mode}-{self.runs:02d}"
        scratch.mkdir(mode=0o700)
        try:
            result = subprocess.run([str(self.path), mode, "--db",
                                     str(Path(state_root) / "data"), "--scratch",
                                     str(scratch), *extra], capture_output=True, text=True,
                                    timeout=1800, stdin=subprocess.DEVNULL)
        except (OSError, subprocess.SubprocessError) as error:
            raise GateError(f"the inspector failed: {type(error).__name__}") from None
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
        expect(result.returncode == 0,
               f"the inspector exited {result.returncode}: {result.stderr.strip()[:200]}")
        return result.stdout

    def tokens(self, state_root, running):
        raw = self.run_mode("tokens", state_root, running)
        return parse_tokens(raw), raw

    def leak_scan(self, state_root, running, markers_path):
        raw = self.run_mode("leak-scan", state_root, running, ("--markers", str(markers_path)))
        return parse_leak_report(raw), raw

    def raw_scan(self, state_root, running, markers_path):
        raw = self.run_mode("raw-scan", state_root, running, ("--markers", str(markers_path)))
        return parse_raw_report(raw), raw

    def terms(self, state_root, running, markers_path):
        raw = self.run_mode("terms", state_root, running, ("--markers", str(markers_path)))
        return parse_terms_report(raw), raw


TOKENS_FORMAT = "upgrade-store-tokens 1"
TOKENS_LINE = re.compile(r"^field153 account=(\d+) grants=((?:\d+(?:,\d+)*)?)$")
TOKENS_END = re.compile(r"^end field153=(\d+)$")
LEAK_FORMAT = "upgrade-store-leak-scan 1"
LEAK_FAMILY = re.compile(r"^cf name=(\S+) values=(\d+) scanned=(\d+) unscanned=(\d+) "
                         r"frames=(\d+) lz4=(\d+)$")
LEAK_UNSCANNED = re.compile(r"^unscanned cf=(\S+) class=([a-z0-9-]+) count=(\d+)$")
LEAK_HIT = re.compile(r"^hit label=([a-z0-9-]+) cf=(\S+) keys=(\d+) values=(\d+)$")
LEAK_END = re.compile(r"^end values=(\d+) scanned=(\d+) unscanned=(\d+)$")


def report_lines(text, form, what):
    lines = text.split("\n")
    expect(len(lines) >= 3 and lines[-1] == "" and lines[0] == form,
           f"the {what} report is not in its format")
    return lines[1:-2], lines[-2]


def parse_tokens(text):
    """The inspector's token-record report: {account: sorted grant ids}."""
    body, last = report_lines(text, TOKENS_FORMAT, "token record")
    end = TOKENS_END.match(last)
    expect(end is not None, "the token record report has no trailer")
    records = {}
    for line in body:
        match = TOKENS_LINE.match(line)
        expect(match is not None, "the token record report holds an unknown line")
        account = int(match[1])
        expect(account not in records, f"the token record report names account {account} twice")
        grants = [int(grant) for grant in match[2].split(",")] if match[2] else []
        expect(grants == sorted(set(grants)), "the token record report's grants are not sorted")
        records[account] = grants
    expect(len(records) == int(end[1]), "the token record report's trailer does not match")
    return records


def parse_leak_report(text):
    """The leak scan's report: per column family counts, unscanned classes and hits."""
    body, last = report_lines(text, LEAK_FORMAT, "leak scan")
    end = LEAK_END.match(last)
    expect(end is not None, "the leak scan report has no trailer")
    families, unscanned, hits = {}, {}, {}
    for line in body:
        if match := LEAK_FAMILY.match(line):
            values, scanned, missed = int(match[2]), int(match[3]), int(match[4])
            expect(match[1] not in families, f"the leak scan names family {match[1]} twice")
            expect(scanned + missed == values, f"family {match[1]}'s counts do not add up")
            families[match[1]] = {"values": values, "scanned": scanned, "unscanned": missed,
                                  "frames": int(match[5]), "lz4": int(match[6])}
        elif match := LEAK_UNSCANNED.match(line):
            key = (match[1], match[2])
            expect(match[1] in families and key not in unscanned,
                   "the leak scan reports an unscanned class out of place")
            unscanned[key] = int(match[3])
        elif match := LEAK_HIT.match(line):
            key = (match[1], match[2])
            expect(match[2] in families and key not in hits,
                   "the leak scan reports a hit out of place")
            hits[key] = {"keys": int(match[3]), "values": int(match[4])}
        else:
            raise GateError("the leak scan report holds an unknown line")
    for name, counts in families.items():
        classes = sum(count for (family, _), count in unscanned.items() if family == name)
        expect(classes == counts["unscanned"],
               f"family {name}'s unscanned classes do not match its count")
    totals = {key: sum(counts[key] for counts in families.values())
              for key in ("values", "scanned", "unscanned")}
    expect((totals["values"], totals["scanned"], totals["unscanned"])
           == (int(end[1]), int(end[2]), int(end[3])),
           "the leak scan report's trailer does not match its families")
    return {"families": families, "unscanned": unscanned, "hits": hits, "totals": totals}


def leak_verdict(report, log_hits, markers, log_controls=()):
    """The leak gate: no private marker in the store or a log, every positive control found
    in the store, every label of `log_controls` (a positive control the lane's traced
    requests carry) found in a log, no unscanned value. `markers` maps each label to private
    or control."""
    for (label, _), _ in report["hits"].items():
        expect(label in markers, f"the leak scan reports an unknown label {label}")
    for label in log_hits:
        expect(label in markers, f"the log scan reports an unknown label {label}")
    found = {}
    for (label, family), hits in report["hits"].items():
        found[label] = found.get(label, 0) + hits["keys"] + hits["values"]
        expect(markers[label] != "private" or not (hits["keys"] or hits["values"]),
               f"the leak scan found private marker {label} in column family {family} "
               f"({hits['keys']} keys, {hits['values']} values)")
    for label, count in log_hits.items():
        expect(markers[label] != "private" or not count,
               f"the log scan found private marker {label} in {count} server logs")
    controls = {label: found.get(label, 0) for label, kind in markers.items()
                if kind == "control"}
    expect(controls, "the leak scan has no positive control")
    for label, count in controls.items():
        expect(count > 0, f"the leak scan did not find positive control {label} in the store")
    logged = {}
    for label in log_controls:
        expect(markers.get(label) == "control", f"log control {label} is not a control")
        logged[label] = log_hits.get(label, 0)
        expect(logged[label] > 0, f"the log scan did not find positive control {label} in "
               "any server log")
    missed = report["totals"]["unscanned"]
    expect(missed == 0, f"the leak scan could not read {missed} values: "
           + ", ".join(f"{family} {kind} {count}"
                       for (family, kind), count in sorted(report["unscanned"].items())))
    return {"controls": controls, "values": report["totals"]["values"],
            "log_controls": logged}


RAW_FORMAT = "upgrade-store-raw-scan 1"
RAW_KIND = re.compile(r"^kind name=(sst|blob|wal|manifest|other) files=(\d+) bytes=(\d+) "
                      r"frames=(\d+) lz4=(\d+) unscanned=(\d+)$")
RAW_UNSCANNED = re.compile(r"^unscanned kind=(\S+) class=([a-z0-9-]+) count=(\d+)$")
RAW_HIT = re.compile(r"^hit label=([a-z0-9-]+) kind=(\S+) files=(\d+)$")
RAW_END = re.compile(r"^end files=(\d+) bytes=(\d+) unscanned=(\d+)$")


def parse_raw_report(text):
    """The raw pass's report: per kind of file counts, unscanned classes and hits."""
    body, last = report_lines(text, RAW_FORMAT, "raw pass")
    end = RAW_END.match(last)
    expect(end is not None, "the raw pass report has no trailer")
    kinds, unscanned, hits = {}, {}, {}
    for line in body:
        if match := RAW_KIND.match(line):
            expect(match[1] not in kinds, f"the raw pass names kind {match[1]} twice")
            kinds[match[1]] = {"files": int(match[2]), "bytes": int(match[3]),
                               "frames": int(match[4]), "lz4": int(match[5]),
                               "unscanned": int(match[6])}
        elif match := RAW_UNSCANNED.match(line):
            key = (match[1], match[2])
            expect(match[1] in kinds and key not in unscanned,
                   "the raw pass reports an unscanned class out of place")
            unscanned[key] = int(match[3])
        elif match := RAW_HIT.match(line):
            key = (match[1], match[2])
            expect(match[2] in kinds and key not in hits and int(match[3]) > 0,
                   "the raw pass reports a hit out of place")
            hits[key] = int(match[3])
        else:
            raise GateError("the raw pass report holds an unknown line")
    for name, counts in kinds.items():
        classes = sum(count for (kind, _), count in unscanned.items() if kind == name)
        expect(classes == counts["unscanned"],
               f"kind {name}'s unscanned classes do not match its count")
    totals = {key: sum(counts[key] for counts in kinds.values())
              for key in ("files", "bytes", "unscanned")}
    expect((totals["files"], totals["bytes"], totals["unscanned"])
           == (int(end[1]), int(end[2]), int(end[3])),
           "the raw pass report's trailer does not match its kinds")
    return {"kinds": kinds, "unscanned": unscanned, "hits": hits, "totals": totals}


def raw_verdict(report, markers, sst_control=False):
    """The raw pass's gate: no private marker in any file of the store, every positive
    control found in one, no unscanned region; with `sst_control`, a positive control in an
    SST file, so the table decoder is shown to find one. `markers` maps each label to its
    kind."""
    found, kinds = {}, {}
    for (label, kind), files in report["hits"].items():
        expect(label in markers, f"the raw pass reports an unknown label {label}")
        expect(markers[label] != "private",
               f"the raw pass found private marker {label} in {files} {kind} files")
        found[label] = found.get(label, 0) + files
        kinds.setdefault(label, []).append(kind)
    controls = {label: found.get(label, 0) for label, kind in markers.items()
                if kind == "control"}
    expect(controls, "the raw pass has no positive control")
    expect(not sst_control or any("sst" in kinds.get(label, ()) for label in controls),
           "the raw pass found no positive control in an SST file")
    for label, count in controls.items():
        expect(count > 0, f"the raw pass did not find positive control {label} in any file")
    missed = report["totals"]["unscanned"]
    expect(missed == 0, f"the raw pass could not read {missed} regions: "
           + ", ".join(f"{kind} {cls} {count}"
                       for (kind, cls), count in sorted(report["unscanned"].items())))
    return {"controls": controls, "files": report["totals"]["files"],
            "kinds": {label: sorted(kinds.get(label, ())) for label in controls}}


TERMS_FORMAT = "upgrade-store-terms 1"
TERMS_UNTOKENED = re.compile(r"^untokened label=([a-z0-9-]+)$")
TERMS_ACCOUNT = re.compile(r"^account index=(email|calendar|contacts|file|other) "
                           r"account=(\d+) keys=(\d+) inline=(\d+) hashed=(\d+)$")
TERMS_TOKEN = re.compile(r"^token label=([a-z0-9-]+) index=(email|calendar|contacts|file|"
                         r"other) account=(\d+) keys=(\d+)$")
TERMS_END = re.compile(r"^end keys=(\d+) accounts=(\d+) global=(\d+) malformed=(\d+)$")
# The indexes a key account's sealed mail and calendars would otherwise feed; its address
# books and files stay in the clear and are indexed as upstream indexes them.
SEALED_INDEXES = ("email", "calendar")


def parse_terms_report(text):
    """The term-key report: per (index, account) counts, marker tokens found by account."""
    body, last = report_lines(text, TERMS_FORMAT, "term-key")
    end = TERMS_END.match(last)
    expect(end is not None, "the term-key report has no trailer")
    untokened, accounts, tokens = set(), {}, {}
    for line in body:
        if match := TERMS_UNTOKENED.match(line):
            untokened.add(match[1])
        elif match := TERMS_ACCOUNT.match(line):
            key = (match[1], int(match[2]))
            keys, inline, hashed = int(match[3]), int(match[4]), int(match[5])
            expect(key not in accounts and keys == inline + hashed and keys > 0,
                   "the term-key report holds a malformed account line")
            accounts[key] = keys
        elif match := TERMS_TOKEN.match(line):
            key = (match[1], match[2], int(match[3]))
            expect(key not in tokens and int(match[4]) > 0,
                   "the term-key report holds a malformed token line")
            tokens[key] = int(match[4])
        else:
            raise GateError("the term-key report holds an unknown line")
    expect(int(end[4]) == 0, f"the term-key report found {end[4]} malformed keys")
    expect((sum(accounts.values()) + int(end[3]), len(accounts)) == (int(end[1]), int(end[2])),
           "the term-key report's trailer does not match its accounts")
    return {"untokened": untokened, "accounts": accounts, "tokens": tokens,
            "keys": int(end[1])}


def terms_verdict(report, markers, keys, ordinary, required):
    """The term-key gate: no Email or Calendar term key under a key account, Email term keys
    under every ordinary control account, no private marker's token under any account, and
    every `required` control's token found. `markers` maps each label to its kind."""
    expect(not report["untokened"], "markers without a 16-hex token: "
           + ", ".join(sorted(report["untokened"])))
    for (label, index, account), count in sorted(report["tokens"].items()):
        expect(label in markers, f"the term-key report names an unknown label {label}")
        expect(markers[label] != "private", f"private marker {label}'s token is a {index} "
               f"term key of account {account} ({count} keys)")
    for account in keys:
        for index in SEALED_INDEXES:
            count = report["accounts"].get((index, account), 0)
            expect(count == 0, f"key account {account} holds {count} {index} term keys")
    summary = {}
    for account in ordinary:
        summary[account] = report["accounts"].get(("email", account), 0)
        expect(summary[account] > 0, f"ordinary control account {account} holds no Email "
               "term key after the reindex")
    controls = {}
    for label in required:
        expect(markers.get(label) == "control", f"required token {label} is not a control")
        controls[label] = sum(count for (name, _, _), count in report["tokens"].items()
                              if name == label)
        expect(controls[label] > 0, f"positive control {label}'s token is not a term key")
    return {"ordinary": summary, "controls": controls, "keys": report["keys"]}


def scan_logs(paths, markers):
    """Server logs searched as text: {label: number of logs holding its marker}."""
    hits = {}
    for path in paths:
        text = Path(path).read_bytes()
        for label, marker in markers.items():
            if marker.encode() in text:
                hits[label] = hits.get(label, 0) + 1
    return hits


def expect_refused(answer, label):
    """A token endpoint answer that must be the refusal `invalid_grant`, with no token."""
    status, body = answer
    expect(status == 400 and isinstance(body, dict) and body.get("error") == "invalid_grant"
           and "access_token" not in body and "refresh_token" not in body,
           f"{label}: the token endpoint answered HTTP {status} "
           f"{body.get('error') if isinstance(body, dict) else ''} where invalid_grant was "
           "required")


def expect_issued(answer, label):
    status, body = answer
    expect(status == 200 and isinstance(body, dict)
           and isinstance(body.get("access_token"), str) and body["access_token"]
           and isinstance(body.get("refresh_token"), str) and body["refresh_token"],
           f"{label}: the token endpoint answered HTTP {status} "
           f"{body.get('error') if isinstance(body, dict) else ''} where tokens were required")
    return body


def expect_retry(first, second):
    """A retry of a superseded refresh token inside the window: the same next refresh token
    (release 6 spec 4.5, step 3) and an access token."""
    first = expect_issued(first, "the first refresh")
    second = expect_issued(second, "the retry inside the window")
    expect(second["refresh_token"] == first["refresh_token"],
           "the retry inside the window returned another refresh token")
    return second


def expect_grantee_denied(read, write, label):
    expect(read in (403, 404), f"{label}: the grantee's read answered HTTP {read}")
    expect(write == 403, f"{label}: the grantee's write answered HTTP {write}")


def expect_applied_once(uids, uid, label):
    count = uids.count(uid)
    expect(count == 1, f"{label}: the attendee's calendars hold the invitation {count} times")


# Evidence.

class Evidence:
    """Sanitized records of every registry and mail call, kept as JSON lines."""

    def __init__(self, redactor):
        self.redactor = redactor
        self.lines = []

    def record(self, step, kind, method, arguments, reply):
        self.lines.append(json.dumps({"step": step, "kind": kind, "method": method,
                                      "arguments": arguments, "reply": list(reply),
                                      "load": list(os.getloadavg()),
                                      "at": rfc3339(utcnow())}, sort_keys=True))

    def note(self, step, **fields):
        self.lines.append(json.dumps({"step": step, "kind": "note", **fields,
                                      "load": list(os.getloadavg()),
                                      "at": rfc3339(utcnow())}, sort_keys=True))

    def text(self):
        return self.redactor.sanitize("\n".join(self.lines) + "\n")


# Mail calls as an account or the administrator.

class Mail:
    def __init__(self, server, users, record, evidence):
        self.server = server
        self.users = users
        self.record = record
        self.evidence = evidence
        self.step = "seed"

    def auth(self, who):
        return self.server.admin if who == "admin" else self.users[who]

    def calls(self, who, calls, using=JMAP_MAIL):
        body = {"using": list(using),
                "methodCalls": [[method, arguments, str(index)]
                                for index, (method, arguments) in enumerate(calls)]}
        status, raw = http(self.server.url + "/jmap/", "POST", json.dumps(body),
                           {"Content-Type": "application/json"}, self.auth(who), timeout=120)
        expect(status == 200, f"JMAP {calls[0][0]} for {who} answered HTTP {status}")
        try:
            replies = json.loads(raw).get("methodResponses")
        except (ValueError, AttributeError):
            raise GateError(f"JMAP {calls[0][0]} for {who} returned invalid JSON") from None
        expect(isinstance(replies, list) and len(replies) == len(calls)
               and all(isinstance(reply, list) and len(reply) == 3
                       and isinstance(reply[1], dict) for reply in replies),
               f"JMAP {calls[0][0]} for {who} returned an invalid response")
        for (method, arguments), reply in zip(calls, replies):
            self.evidence.record(self.step, f"mail as {who}", method, arguments,
                                 (reply[0], reply[1]))
        return [(reply[0], reply[1]) for reply in replies]

    def account_of(self, target):
        return account_record(self.record, target)["mail"]

    def query(self, who, target, condition):
        """Email/query's ids and queryState, or None while keyed search is unavailable."""
        ((name, result),) = self.calls(who, [("Email/query", {
            "accountId": self.account_of(target), "filter": condition})])
        if name == "error" and is_unavailable(result):
            return None
        expect(name == "Email/query", f"Email/query of {target} answered {name} "
               f"{result.get('type')}")
        ids = result.get("ids")
        expect(isinstance(ids, list) and all(isinstance(i, str) for i in ids),
               f"Email/query of {target} returned no ids")
        return ids, result.get("queryState")

    def served(self, who, target, condition, bound, label):
        """Repeat a keyed content query until served; never a wrong result on the way."""
        deadline = time.monotonic() + bound
        unavailable = 0
        while True:
            answer = self.query(who, target, condition)
            if answer is not None:
                return answer, unavailable
            unavailable += 1
            expect(time.monotonic() < deadline,
                   f"{label}: keyed search stayed unavailable for {bound} seconds")
            time.sleep(1)

    def email_state(self, who, target):
        ((name, result),) = self.calls(who, [("Email/get", {
            "accountId": self.account_of(target), "ids": [], "properties": ["id"]})])
        expect(name == "Email/get", f"Email/get of {target} answered {name} "
               f"{result.get('type')}")
        return runner.response_string(result, "state", "Email/get")

    def changes(self, who, target, since):
        ((name, result),) = self.calls(who, [("Email/changes", {
            "accountId": self.account_of(target), "sinceState": since})])
        return name, result


def is_unavailable(result):
    return (result.get("type") == "unsupportedFilter"
            and str(result.get("description", "")).endswith(UNAVAILABLE))


# The run.

def message(sender_header, recipients, subject, message_id, body):
    lines = [f"From: {sender_header}", f"To: {', '.join(recipients)}", f"Subject: {subject}",
             f"Message-ID: {message_id}", "Date: Tue, 10 Nov 2026 09:00:00 +0000",
             "MIME-Version: 1.0", "Content-Type: text/plain; charset=utf-8", "", body, ""]
    return "\r\n".join(lines).encode()


class Run:
    """One harness run: binaries, seed, lanes, inspection and the sanitized evidence."""

    def __init__(self, args):
        self.args = args
        self.lines = []
        self.redactor = runner.Redactor()
        self.evidence = Evidence(self.redactor)
        self.record = {}
        self.users = {}
        self.server = None
        self.servers = []
        self.work = None
        self.owned_work = False
        self.seed_root = None
        self.sealed = None
        self.passed = []
        self.lane_roles = None
        # Copy B's secrets and private markers: process memory only, never the record.
        self.production = {}
        # Part C: the vacation fixture's settings and subject markers (memory only), the
        # outbound sink, and the negative seed (its own store, ports and administrator).
        self.vacation = {"tokens": {}, "texts": []}
        self.sink = None
        self.negative = None

    def classify_reply(self, subject):
        """The responder whose subject marker a relayed reply carries, or None."""
        for label, token in self.vacation["tokens"].items():
            if token in subject:
                return label
        return None

    def log(self, line):
        line = self.redactor.sanitize(line)
        self.lines.append(f"{rfc3339(utcnow())} {line}")
        print(PREFIX + line, flush=True)

    def step(self, name, function, *args):
        self.log("step: " + name)
        started = time.monotonic()
        try:
            result = function(*args)
        except GateError:
            raise
        except RuntimeError as error:
            raise GateError(f"{name}: {error}") from None
        self.evidence.note(name, seconds=round(time.monotonic() - started, 1))
        return result

    def expired(self, signum, frame):
        raise fresh_store.GateTimeout(f"timed out after {self.args.timeout} seconds")

    def run(self):
        logs = runner.log_directory(self.args.log_dir)
        failed = True
        previous = signal.signal(signal.SIGALRM, self.expired)
        signal.setitimer(signal.ITIMER_REAL, self.args.timeout)
        try:
            self.prepare()
            self.step("seed the store with the writer", self.seed)
            self.step("seal and inspect the seed", self.seal_seed)
            if NEGATIVE_LANE in self.args.lanes:
                self.step("seed the negative store with the writer", seed_negative, self)
            for lane in self.args.lanes:
                self.step(f"lane {lane}", self.lane, lane)
                self.check_seed(f"after lane {lane}")
            self.step("hash both binaries again", self.check_binaries)
            failed = False
            word = verdict(self.record, failed=False)[1]
            self.log(f"{word}: seed and lanes {', '.join(self.args.lanes)} "
                     f"({self.record.get('evidence')} evidence)")
        except HarnessError as error:
            self.log("HARNESS ERROR: " + str(error))
        except (GateError, fresh_store.GateTimeout) as error:
            self.log("FAILED: " + str(error))
        except Exception as error:  # noqa: BLE001 (every other exception fails the run)
            # The raising frame's file, line and function, never the exception's message,
            # which can hold a value the redactor has not seen.
            frames = traceback.extract_tb(error.__traceback__)
            where = (f" at {Path(frames[-1].filename).name}:{frames[-1].lineno} "
                     f"({frames[-1].name})" if frames else "")
            self.log(f"FAILED: {type(error).__name__} in the harness{where}")
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0)
            signal.signal(signal.SIGALRM, previous)
            if self.sink is not None:
                self.sink.close()
            for server in self.servers:
                try:
                    server.close()
                except (RuntimeError, OSError, subprocess.SubprocessError):
                    failed = True
                    self.log("FAILED: a server could not be stopped")
            self.retain(logs)
            os.close(logs)
            self.cleanup()
        return verdict(self.record, failed)[0]

    def check_binaries(self):
        """Both executables still have the digests checked at the start (review A16)."""
        for role, path in (("writer", self.args.old_binary),
                           ("candidate", self.args.candidate_binary)):
            expect_same_binary(path, self.record[role]["sha256"], role)
        self.log("both binaries hashed again after the last lane: unchanged")

    # Preparation.
    def prepare(self):
        args = self.args
        writer = binary_identity(args.old_binary, WRITER, "writer", args.old_sha256)
        candidate = binary_identity(args.candidate_binary, CANDIDATE, "candidate",
                                    args.candidate_sha256, args.candidate_source)
        check_pair(writer, candidate)
        passkey = Path(args.passkey_client)
        expect(passkey.is_file() and os.access(passkey, os.X_OK),
               "the passkey client does not exist or is not executable")
        pinned = bool(args.old_sha256 and args.candidate_sha256 and args.candidate_source)
        self.record.update(writer=writer, candidate=candidate,
                           evidence="pinned-digest" if pinned else "development",
                           lanes=list(args.lanes), hold=args.hold, page_size=args.page_size)
        self.log(f"writer: fork {writer['fork']} on upstream {writer['upstream']}, source "
                 f"{writer['source']}, sha256 {writer['sha256']}")
        self.log(f"candidate: fork {candidate['fork']} on upstream {candidate['upstream']}, "
                 f"source {candidate['source']}, sha256 {candidate['sha256']}")
        self.log("evidence class: " + self.record["evidence"]
                 + ("" if pinned else " (no expected digests or source were given)"))
        if args.work_dir is None:
            self.work = Path(tempfile.mkdtemp(prefix="stalwart-upgrade-store-")).resolve()
            self.owned_work = True
        else:
            self.work = Path(args.work_dir).absolute()
            expect(not os.path.lexists(self.work), "the work directory already exists")
            self.work.mkdir(mode=0o700)
            self.work = self.work.resolve()
        os.chmod(self.work, 0o700)
        for name in ("seed", "negative", "destroying", "lanes", "copies", "server-logs",
                     "scratch"):
            (self.work / name).mkdir(mode=0o700)
        self.seed_root = self.work / "seed" / "state"
        self.seed_root.mkdir(mode=0o700)
        log_dir = Path(args.log_dir).absolute()
        roots = ([self.seed_root, self.work / "negative" / "state"]
                 + [self.work / "lanes" / lane for lane in args.lanes])
        check_distinct_roots(roots + [log_dir])
        self.inspector = Inspector(args.inspector, self.work / "scratch")
        # The outbound sink of every server of the run: the vacation route relays the replies
        # to the test senders' remote domain here, and nothing else is routed to it.
        self.sink = upgrade_vacation.Sink(0, self.classify_reply)
        self.log(f"vacation sink listening on 127.0.0.1:{self.sink.port}")

    # The seed.
    def seed(self):
        server = fresh_store.FreshServer(self.args.old_binary, self.seed_root)
        self.redactor = server.redactor
        self.evidence.redactor = server.redactor
        self.server = server
        self.servers.append(server)
        self.seed_admin = server.admin
        server.bootstrap()
        self.record["ports"] = {"http": server.http_port, "imap": server.imap_port,
                                "smtp": server.smtp_port}
        self.mail = Mail(server, self.users, self.record, self.evidence)
        for name, function in SEED_STEPS:
            self.step("seed: " + name, function, self)
        self.step("seed: quiesce the writer", self.quiesce, server)
        self.step("seed: trace the lanes", trace_lanes, self, server)
        server.stop_clean()
        server.close()
        self.servers.remove(server)
        validate_fixture(self.record)
        validate_production(self.record)
        # The record of expected ids and per-copy inputs lives beside the seed, never in it.
        record = self.work / "seed" / "record.json"
        record.write_text(json.dumps(public_record(self.record), indent=1, sort_keys=True))
        os.chmod(record, 0o400)
        # The writer's output is a log, not state: it leaves the seed before sealing.
        shutil.move(str(self.seed_root / "server.log"),
                    str(self.work / "server-logs" / "writer-seed.log"))

    def quiesce(self, server, bound=300):
        deadline = time.monotonic() + bound
        partitions = account_partitions(server)
        while True:
            queued = server.jmap("x:QueuedMessage/query", {}).get("ids")
            indexes = server.objects("IndexQueueStatus")
            direct = partition_reads(server_call(server), partitions)["list"]
            tasks = server.objects("Task")
            if quiesced(queued, indexes, tasks, rfc3339(utcnow()), direct):
                later = sorted(task.get("@type", "?") for task in tasks)
                self.log("quiesced: no queued message, no index work, no task due"
                         + (f"; scheduled later: {', '.join(later)}" if later else ""))
                return
            expect(time.monotonic() < deadline, f"work did not drain within {bound} seconds")
            time.sleep(0.5)

    def seal_seed(self):
        before = tree_digest(self.seed_root)
        seal(self.seed_root)
        check_sealed(self.seed_root)
        self.sealed = before
        self.record["seed_digest"] = before
        self.log(f"seed sealed: tree sha256 {before}")
        inspection, raw = self.inspector.inspect(self.seed_root, running=False)
        self.evidence.note("seed inspection", report=raw)
        offline = {}
        for target in (*KEY_ACCOUNTS, *PRODUCTION_KEYS):
            account = account_record(self.record, target)["number"]
            first = inspection["field152"].get(account)
            links = sorted(inspection["links"].get(account, set()))
            expect(first == 1, f"{target}: the seed's field 152 is not a version 1 manifest")
            expect(links, f"{target}: the seed holds no Principal/document-0 blob link")
            offline[target] = {"first": first, "links": links}
        self.record["offline"] = offline
        self.log("seed inspection: K1-K3 and the shared base's key accounts hold version 1 "
                 "manifests with "
                 + ", ".join(str(len(offline[t]["links"])) for t in (*KEY_ACCOUNTS,
                                                                   *PRODUCTION_KEYS))
                 + " linked blobs")
        tokens, raw = self.inspector.tokens(self.seed_root, running=False)
        self.evidence.note("seed token records", report=raw)
        expect_token_grants(self.record, tokens, set(OAUTH_KINDS), "the seed")
        self.log("seed inspection: the key owner's token record holds the three seeded grants")
        self.check_seed("after the seed inspection")

    def check_seed(self, when):
        expect(tree_digest(self.seed_root) == self.sealed, f"the seed changed ({when})")
        check_sealed(self.seed_root)
        if self.negative is not None and self.negative.get("sealed"):
            root = self.negative["root"]
            expect(tree_digest(root) == self.negative["sealed"],
                   f"the negative seed changed ({when})")
            check_sealed(root)
        self.log(f"seed unchanged {when}")

    # Lanes.
    def lane(self, name):
        if name == DESTROYING_LANE:
            # A disposable store of its own; the sealed seed is not copied.
            return lane_destroying(self)
        lane_root = self.work / "lanes" / name
        copy_lane(self.seed_root, self.seed_root, lane_root, self.sealed)
        self.log(f"{name}: copied the sealed seed; the copy's tree sha256 is {self.sealed}, its "
                 "configuration points into the lane and it shares no file with the seed")
        log_dir = self.work / "server-logs"
        server = LaneServer(self.args.candidate_binary, lane_root, self.record,
                            self.admin, self.redactor, log_dir, name)
        self.servers.append(server)
        self.mail = Mail(server, self.users, self.record, self.evidence)
        self.mail.step = name
        self.lane_roles = None
        context = LaneContext(self, server, name)
        try:
            LANES[name](context)
            if server.child is not None:
                server.stop_clean()
        finally:
            server.close()
            self.servers.remove(server)
            shutil.rmtree(lane_root, ignore_errors=True)

    @property
    def admin(self):
        return self.seed_admin

    def cleanup(self):
        if self.work is None:
            return
        for root in (self.seed_root, self.work / "negative" / "state"):
            if root is not None and root.exists():
                unseal(root)
        if self.owned_work:
            shutil.rmtree(self.work, ignore_errors=True)
        else:
            # Keep only nothing that is a store: remove seed and lanes, keep nothing else.
            for name in ("seed", "negative", "destroying", "lanes", "copies", "scratch"):
                shutil.rmtree(self.work / name, ignore_errors=True)

    def retain(self, logs):
        server_logs = self.work / "server-logs" if self.work else None
        texts = {}
        if server_logs is not None and server_logs.is_dir():
            for path in sorted(server_logs.iterdir()):
                texts["server-" + path.name] = path.read_text(errors="replace")
        texts["upgrade-store.log"] = "\n".join(self.lines) + "\n"
        if getattr(self, "matrix_table", None):
            texts["matrix.md"] = self.matrix_table
        texts["evidence.jsonl"] = self.evidence.text()
        texts["record.json"] = json.dumps(public_record(self.record), indent=1,
                                          sort_keys=True) + "\n"
        for name, content in texts.items():
            try:
                runner.retain_log(logs, name, self.redactor.sanitize(content))
            except OSError:
                print(PREFIX + "could not retain " + name, file=sys.stderr)


def public_record(record):
    """The run's record without anything but ids, states, digests and counts."""
    return {key: value for key, value in record.items() if key != "secrets"}


class LaneContext:
    """What a lane function uses: its server, the mail and registry calls, the checks."""

    def __init__(self, run, server, name):
        self.run = run
        self.server = server
        self.name = name
        self.mail = run.mail
        self.record = run.record
        self.args = run.args
        self.log = run.log

    def registry(self, step):
        return Registry(self.server, self.run.evidence, f"{self.name}: {step}")

    def use(self, server):
        """Make `server` (another binary on a copy, or on this copy) the lane's server; every
        server of a lane listens on the seed's ports, so the lane's mail calls follow it."""
        previous, self.server = self.server, server
        return previous

    def start(self, **flags):
        """Start the lane's server with this start's flags only; check that each flag acted
        and that an absent flag did not."""
        start = self.run.step(f"{self.name}: start the {self.server.role}", self.server.start,
                              False, flags)
        self.log(f"{self.name}: start {start['number']} (pid {start['pid']}), flags "
                 f"{sorted(start['flags']) or 'none'}")
        output = self.server.start_output(start)
        mode = flags.get("STALWART_CONVERT_LEGACY_VACATION")
        start["vacation"] = vacation_outcome(output, mode)
        if mode is not None:
            summary = start["vacation"]
            self.log(f"{self.name}: vacation {mode}: {summary}")
            expect(summary["conflicts"] == 0 and summary["converted"] == summary["candidates"],
                   f"{self.name}: the vacation {mode} start reported {summary}")
        roles = default_roles(self.server)
        if "STALWART_UPDATE_ROLE_PERMISSIONS" in flags:
            gained = check_role_update(self.record["roles"], roles, updated=True)
            self.run.lane_roles = roles
            self.log(f"{self.name}: default roles kept every old permission and gained "
                     f"{len(gained)}")
        else:
            expect(roles == (self.run.lane_roles or self.record["roles"]),
                   f"{self.name}: the roles changed on a start without the role flag")
        return start

    def stop(self):
        self.run.step(f"{self.name}: stop the {self.server.role}", self.server.stop_clean)

    def restart(self):
        self.stop()
        return self.start()

    def inspect(self):
        inspection, raw = self.run.inspector.inspect(self.server.directory,
                                                     running=self.server.child is not None)
        self.run.evidence.note(f"{self.name}: inspection", report=raw)
        return inspection

    def number(self, target):
        return account_record(self.record, target)["number"]


# Seed steps (part A). Later parts append their own to SEED_STEPS.

def seed_shared_base(run):
    """fresh_store's ordinary account, key owner and key grantee, with pins, mail, calendars
    and a view share; B and C extend this base."""
    base = fresh_store.Gate(run.server, run.log)
    base.create()
    run.base = base
    run.users.update({f"base-{name}": auth for name, auth in base.users.items()})
    run.record["base"] = {"domain": fresh_store.DOMAIN,
                          "accounts": sorted(base.users),
                          "mail_accounts": dict(base.mail_ids)}


def seed_search_fixture(run):
    """Task 6's O1, K1, K2 and K3, the needle and the decoy, keyed queries until served."""
    server = run.server
    domain = server.domain(DOMAIN)
    accounts = {}
    for name in (O1, *KEY_ACCOUNTS):
        username, password = server.account(domain, DOMAIN, name, key=name != O1)
        run.users[name] = (username, password)
        accounts[name] = {"address": username, "key": name != O1}
    registry = {obj.get("name"): obj for obj in server.objects("Account")
                if obj.get("domainId") == domain}
    for name, account in accounts.items():
        expect(name in registry, f"{name}: the registry does not list the account")
        account["registry"] = registry[name]["id"]
        status, body = http(server.url + "/jmap/session", auth=run.users[name])
        expect(status == 200, f"JMAP session for {name} answered HTTP {status}")
        primary = json.loads(body).get("primaryAccounts", {})
        account["mail"] = runner.response_string(primary, "urn:ietf:params:jmap:mail",
                                                 "JMAP session")
        account["number"] = decode_id(account["registry"])
        expect(decode_id(account["mail"]) == account["number"],
               f"{name}: the mail account id and the registry id differ")
    run.record["accounts"] = accounts
    run.record["domain"] = DOMAIN
    # The needle and the decoy go to O1 as well as to the key accounts, so their bodies are
    # not private markers (O1 holds them in the clear); they carry a shared search token,
    # outside the leak scans' marker set (review A13).
    marker = uuid.uuid4().hex
    recipients = [accounts[name]["address"] for name in accounts]
    sender = run.base.user(fresh_store.ORDINARY)
    needle = message(NEEDLE_FROM, recipients, f"Upgrade store needle {marker}",
                     NEEDLE_MESSAGE_ID,
                     f"Synthetic upgrade fixture; shared search token za-upgrade-needle-{marker}.")
    decoy = message(DECOY_FROM, recipients, f"Upgrade store decoy {marker}",
                    f"<decoy-{marker}@decoy-relay.example>",
                    f"Synthetic upgrade decoy; shared search token za-upgrade-decoy-{marker}.")
    for raw in (needle, decoy):
        try:
            with smtplib.SMTP_SSL("127.0.0.1", server.smtp_port, context=tls_context(),
                                  timeout=30) as smtp:
                smtp.login(*sender)
                refused = smtp.sendmail(sender[0], recipients, raw)
        except (smtplib.SMTPException, OSError) as error:
            raise GateError(f"SMTP submission failed: {type(error).__name__}") from None
        expect(not refused, "SMTP submission refused a fixture recipient")
    run.log("submitted the needle and the decoy to O1, K1, K2 and K3")
    run.quiesce(server)
    mail = run.mail
    o1 = {}
    probe = mail.query("admin", O1, PROBE)
    full = mail.query("admin", O1, FULL)
    decoys = mail.query("admin", O1, DECOY)
    expect(probe is not None and full is not None and decoys is not None,
           "O1's ordinary query was unavailable")
    expect(len(full[0]) == 1 and len(decoys[0]) == 1,
           "the writer's full-address or decoy query did not find exactly one message")
    o1.update(needle=full[0][0], decoy=decoys[0][0], probe_old=probe[0])
    o1["needle_uid"], o1["decoy_uid"], o1["imap_probe_old"] = imap_uids(run, O1)
    run.record["o1"] = o1
    run.log(f"O1 under the writer: full address finds {o1['needle']}, IMAP UID "
            f"{o1['needle_uid']}; observed, not required: probe {o1['probe_old']}, IMAP probe "
            f"{o1['imap_probe_old']}")
    keyed = {}
    for target in KEY_ACCOUNTS:
        (ids, query_state), unavailable = mail.served(target, target, FULL, 300,
                                                      f"{target} under the writer")
        expect(len(ids) == 1, f"{target}: the writer's keyed query found {len(ids)} messages")
        (decoy_ids, _), _ = mail.served(target, target, DECOY, 300, target)
        expect(len(decoy_ids) == 1 and decoy_ids != ids, f"{target}: the decoy is not distinct")
        state = mail.email_state(target, target)
        name, result = mail.changes(target, target, state)
        expect(name == "Email/changes" and not (result.get("created") or result.get("updated")
                                                 or result.get("destroyed")),
               f"{target}: the writer's Email/changes from its own state reported changes")
        keyed[target] = {"needle": ids[0], "decoy": decoy_ids[0], "query_state": query_state,
                         "email_state": state, "changes_new_state": result.get("newState"),
                         "unavailable_before_served": unavailable}
        run.log(f"{target} under the writer: served after {unavailable} unavailable answers, "
                f"needle {ids[0]}")
    run.record["keys"] = keyed
    run.record["roles"] = default_roles(server)


def imap_uids(run, who):
    connection = imaplib.IMAP4_SSL("127.0.0.1", run.server.imap_port,
                                   ssl_context=tls_context(), timeout=30)
    try:
        try:
            connection.login(*run.users[who])
        except imaplib.IMAP4.error:
            raise GateError(f"IMAP login refused for {who}") from None
        status, _ = connection.select("INBOX", readonly=True)
        expect(status == "OK", f"{who}: IMAP SELECT answered {status}")
        found = []
        for criteria in (f'FROM "{NEEDLE_FROM}"', f'FROM "{DECOY_FROM}"', "FROM migrationneedle"):
            status, data = connection.uid("SEARCH", criteria)
            expect(status == "OK", f"{who}: IMAP UID SEARCH answered {status}")
            found.append([int(uid) for uid in (data[0] or b"").split()])
    finally:
        try:
            connection.logout()
        except (imaplib.IMAP4.error, OSError):
            pass
    needle, decoy, probe = found
    expect(len(needle) == 1 and len(decoy) == 1,
           f"{who}: IMAP did not find exactly one needle and one decoy")
    return needle[0], decoy[0], probe


def default_roles(server):
    """The enabled permissions of the default roles, by role id."""
    roles = {}
    for role in server.objects("Role"):
        enabled = role.get("enabledPermissions") or {}
        names = sorted(enabled if isinstance(enabled, dict) else enabled)
        roles[role["id"]] = names
    return roles


# The lane servers' tracer level (review A3): request and response bodies and the mail
# protocols' raw input and output, the request events that can carry content, are written
# only at `trace` (crates/trc/src/event/enums_impl.rs, `EventType::level`: HttpEvent's
# RequestBody and ResponseBody, Imap, Pop3, Smtp and ManageSieve RawInput and RawOutput);
# MessageIngest's Ham, ImapAppend and JmapAppend are `info`. `trace` is the lowest level
# that writes both. The seed's own steps run at the provisioning level (`warn`); the
# setting is stored, so every copy of the seed starts at this level.
LANE_TRACE_LEVEL = "trace"


def trace_lanes(run, server):
    tracers = server.objects("Tracer")
    expect(tracers, "the seed has no tracer to raise")
    for tracer in tracers:
        server.update("Tracer", tracer["id"], {"level": LANE_TRACE_LEVEL})
    levels = {tracer.get("level") for tracer in server.objects("Tracer")}
    expect(levels == {LANE_TRACE_LEVEL}, f"the seed's tracers read back at {levels}")
    run.log(f"seed: {len(tracers)} tracer(s) set to {LANE_TRACE_LEVEL} for the lanes")


SEED_STEPS = [("the shared base: ordinary, key owner, key grantee and a share",
               seed_shared_base),
              ("Task 6's search fixture", seed_search_fixture)]


# Lane helpers (Task 6's specification).

def baseline_probe(lane):
    """Record O1's probe before the reindex: an observation, never a condition."""
    probe = lane.mail.query("admin", O1, PROBE)
    expect(probe is not None, "O1's baseline query was unavailable")
    lane.record.setdefault("observations", {})[f"{lane.name} baseline probe"] = probe[0]
    lane.log(f"{lane.name}: baseline before the reindex (observed, not required): O1's probe "
             f"returned {probe[0]}")


def reindex(lane, targets):
    call = lane.registry("reindex")
    accounts = {target: account_record(lane.record, target)["registry"] for target in targets}
    tasks, due = create_reindex_tasks(call, accounts, lane.args.hold)
    lane.log(f"{lane.name}: reindex tasks due {due}: "
             + ", ".join(f"{target} {task}" for target, task in tasks.items()))
    check_seen(call, tasks, accounts, due=due)
    lane.log(f"{lane.name}: every reindex task seen pending before its due time")
    polls = wait_retired(call, tasks, lane.args.task_bound)
    lane.log(f"{lane.name}: every reindex task retired after {polls} polls")
    partitions = target_partitions(lane.record, targets)
    drained = drain_index_queue(call, partitions, lane.args.page_size, lane.args.drain_rounds,
                                lane.args.drain_bound)
    lane.run.evidence.note(f"{lane.name}: queue drain", page_size=lane.args.page_size,
                           rounds=drained["rounds"], transcript=drained["transcript"])
    lane.log(f"{lane.name}: Email index queue drained in {drained['rounds']} rounds "
             f"(P = {lane.args.page_size})")
    final_total_check(call, partitions)
    lane.log(f"{lane.name}: final calculateTotal query answered total 0")
    return tasks


def positive_control(lane):
    """After the reindex O1's probe finds exactly the recorded message over JMAP and IMAP."""
    o1 = lane.record["o1"]
    probe = lane.mail.query("admin", O1, PROBE)
    full = lane.mail.query("admin", O1, FULL)
    expect(probe is not None and full is not None, "O1's query was unavailable")
    expect(probe[0] == [o1["needle"]], f"{lane.name}: O1's probe after the reindex returned "
           f"{probe[0]} instead of the recorded message")
    expect(o1["needle"] in full[0] and o1["decoy"] not in full[0],
           f"{lane.name}: O1's full-address query lost the message or found the decoy")
    connection = imaplib.IMAP4_SSL("127.0.0.1", lane.server.imap_port,
                                   ssl_context=tls_context(), timeout=30)
    try:
        try:
            connection.login(*lane.run.users[O1])
        except imaplib.IMAP4.error:
            raise GateError("IMAP login refused for O1") from None
        status, _ = connection.select("INBOX", readonly=True)
        expect(status == "OK", f"O1: IMAP SELECT answered {status}")
        status, data = connection.uid("SEARCH", "FROM migrationneedle")
        expect(status == "OK", f"O1: IMAP UID SEARCH answered {status}")
        uids = [int(uid) for uid in (data[0] or b"").split()]
    finally:
        try:
            connection.logout()
        except (imaplib.IMAP4.error, OSError):
            pass
    expect(uids == [o1["needle_uid"]], f"{lane.name}: IMAP UID SEARCH FROM migrationneedle "
           f"returned {uids} instead of the recorded UID")
    lane.log(f"{lane.name}: positive control after the reindex: JMAP {o1['needle']} and IMAP "
             f"UID {o1['needle_uid']}; the decoy never matched")


def keyed_rebuild(lane, target):
    """Unavailable until served, the right result, one cannotCalculateChanges; the state of
    the first served response is returned for the restart check."""
    keys = lane.record["keys"][target]
    (full, _), unavailable = lane.mail.served(target, target, FULL, lane.args.rebuild_bound,
                                              f"{lane.name}: {target}")
    expect(full == [keys["needle"]], f"{lane.name}: {target}'s first served query returned "
           f"{full} instead of the recorded message")
    (ids, _), _ = lane.mail.served(target, target, PROBE, lane.args.rebuild_bound, target)
    expect(ids == [keys["needle"]], f"{lane.name}: {target}'s probe query returned "
           f"{ids} instead of the recorded message")
    state = lane.mail.email_state(target, target)
    name, result = lane.mail.changes(target, target, keys["email_state"])
    expect(name == "error" and result.get("type") == "cannotCalculateChanges",
           f"{lane.name}: {target}'s Email/changes from the writer's state answered {name} "
           f"{result.get('type')}")
    lane.log(f"{lane.name}: {target}: served after {unavailable} unavailable answers; the "
             "writer's state answers cannotCalculateChanges")
    return state


def continuity(lane, target, state):
    """After a restart the first served state still answers Email/changes without changes."""
    name, result = lane.mail.changes(target, target, state)
    expect(name == "Email/changes", f"{lane.name}: {target}'s Email/changes from the first "
           f"served state answered {name} {result.get('type')} after the restart")
    expect(not (result.get("created") or result.get("updated") or result.get("destroyed")),
           f"{lane.name}: {target}'s Email/changes reported changes after the restart")
    answer = lane.mail.query(target, target, PROBE)
    expect(answer is not None and answer[0] == [lane.record["keys"][target]["needle"]],
           f"{lane.name}: {target}'s query after the restart was not served correctly")
    lane.log(f"{lane.name}: {target}: no second boundary across the restart")


def expect_rebuilt(lane, inspection, target):
    number = lane.number(target)
    old = set(lane.record["offline"][target]["links"])
    expect(inspection["field152"].get(number) == 2,
           f"{lane.name}: {target}'s field 152 is not a version 2 manifest")
    left = old & inspection["links"].get(number, set())
    expect(not left, f"{lane.name}: {len(left)} of {target}'s version 1 links remain")


def expect_version_one(lane, inspection, target):
    """The lane copy still holds `target`'s version 1 manifest and every link the seed's
    inspection recorded (the precondition of a destruction check)."""
    number = lane.number(target)
    old = set(lane.record["offline"][target]["links"])
    expect(inspection["field152"].get(number) == 1,
           f"{lane.name}: {target}'s field 152 is not the version 1 manifest")
    missing = old - inspection["links"].get(number, set())
    expect(old and not missing,
           f"{lane.name}: {len(missing)} of {target}'s version 1 links are missing")


def expect_reset(lane, inspection, target):
    number = lane.number(target)
    old = set(lane.record["offline"][target]["links"])
    expect(number not in inspection["field152"],
           f"{lane.name}: {target}'s field 152 is still present")
    left = old & inspection["links"].get(number, set())
    expect(not left, f"{lane.name}: {len(left)} of {target}'s version 1 links remain")


def destroy_account(lane, target, bound=600):
    call = lane.registry(f"destroy {target}")
    registry_id = lane.record["accounts"][target]["registry"]
    name, result = call("x:Account/set", {"destroy": [registry_id]})
    expect(name == "x:Account/set" and registry_id in (result.get("destroyed") or []),
           f"{lane.name}: {target} was not destroyed")
    deadline = time.monotonic() + bound
    while True:
        name, accounts = call("x:Account/get", {"ids": [registry_id],
                                                "properties": ["id"]})
        gone = name == "x:Account/get" and registry_id in (accounts.get("notFound") or [])
        name, tasks = call("x:Task/get", {})
        pending = [task for task in tasks.get("list") or []
                   if task.get("@type") == "DestroyAccount"
                   and task.get("accountId") == registry_id]
        if gone and not pending:
            break
        expect(time.monotonic() < deadline,
               f"{lane.name}: {target}'s destruction did not finish within {bound} seconds")
        time.sleep(1)
    lane.log(f"{lane.name}: {target} destroyed; no destroy task remains")


# Lanes (part A). Later parts add their own to LANES.

def lane_gate(lane):
    lane.start()
    baseline_probe(lane)
    reindex(lane, (O1, K2))
    positive_control(lane)
    lane.stop()
    inspection = lane.inspect()
    expect_reset(lane, inspection, K2)
    expect_version_one(lane, inspection, K3)
    lane.log(f"{lane.name}: offline: K2's field 152 and version 1 links are gone; K3 still "
             f"holds its version 1 manifest and all "
             f"{len(lane.record['offline'][K3]['links'])} recorded links before its deletion")
    lane.start()
    keyed_rebuild(lane, K2)
    destroy_account(lane, K3)
    state = keyed_rebuild(lane, K1)
    lane.stop()
    inspection = lane.inspect()
    expect(lane.number(K3) not in inspection["field152"],
           f"{lane.name}: K3's field 152 survived its destruction")
    left = set(lane.record["offline"][K3]["links"]) & inspection["links"].get(
        lane.number(K3), set())
    expect(not left, f"{lane.name}: {len(left)} of K3's links survived its destruction")
    expect_rebuilt(lane, inspection, K1)
    expect_rebuilt(lane, inspection, K2)
    lane.log(f"{lane.name}: offline: K3 gone; K1 and K2 hold version 2 manifests without "
             "their version 1 links")
    lane.start()
    continuity(lane, K1, state)
    lane.stop()


# Messages delivered to K3 before its first keyed request, so its rebuild spans several
# passes (ZA_SEARCH_PASS_CAP, 48 items by default) and a delivery can land while it runs.
CONCURRENT_FILLERS = 300


def concurrent_verdict(answers, new_id, overlap):
    """The design's rule for a delivery during the first keyed rebuild (design line 183, "Keep
    the existing incomplete/unavailable response while rebuilding and serve the new terms only
    once the relevant pass completes"): an answer is unavailable, or served without another
    id, and the new message is served once its pass completes. The design does not require
    the rebuild to outlast the first request, so a served first answer passes; `overlap`
    records whether the delivery committed while the first keyed request was still running.
    Each answer holds the query's ids (None: unavailable) and whether the message was listed
    by a keyed Email/get made before the query."""
    expect(len(answers) >= 2, "the concurrent delivery holds fewer than two keyed answers")
    for number, answer in enumerate(answers, 1):
        ids = answer["ids"]
        if ids is None:
            continue
        allowed = ([[new_id]] if answer["visible"] else [[], [new_id]])
        expect(ids in allowed, f"keyed query {number} during the concurrent delivery was "
               f"served {len(ids)} ids where {'the new message' if answer['visible'] else 'none or the new message'} was allowed")
    expect(answers[-1]["ids"] == [new_id], "the new message was not served once the pass "
           "completed")
    after = [answer for answer in answers if answer["visible"] and answer["ids"] is None]
    return {"answers": len(answers),
            "unavailable": sum(1 for answer in answers if answer["ids"] is None),
            "unavailable_after": len(after), "overlap": bool(overlap)}


def set_throttles(lane, enabled):
    """Set the inbound throttles' `enable` (upstream's defaults: 5 messages a second per IP,
    25 an hour per sender domain and recipient): `enabled` is a bool for every throttle or a
    {id: bool} map; the previous map is returned. The caller restarts the server."""
    previous = {}
    for throttle in lane.server.objects("MtaInboundThrottle"):
        previous[throttle["id"]] = throttle.get("enable", True)
        value = enabled if isinstance(enabled, bool) else enabled.get(throttle["id"])
        if value is not None and value != previous[throttle["id"]]:
            lane.server.update("MtaInboundThrottle", throttle["id"], {"enable": value})
    return previous


# Messages per SMTP session: the product answers 452 4.4.5 after `MtaStageData.maxMessages`
# messages in one session (default 10).
SUBMIT_PER_SESSION = 5


def submit(lane, sender, recipient, messages, label):
    try:
        for start in range(0, len(messages), SUBMIT_PER_SESSION):
            with smtplib.SMTP_SSL("127.0.0.1", lane.server.smtp_port, context=tls_context(),
                                  timeout=120) as smtp:
                smtp.login(*sender)
                for raw in messages[start:start + SUBMIT_PER_SESSION]:
                    expect(not smtp.sendmail(sender[0], [recipient], raw),
                           f"{label}: SMTP refused the recipient")
    except (smtplib.SMTPException, OSError) as error:
        raise GateError(f"{label}: SMTP submission failed: {type(error).__name__}") from None


def concurrent_delivery(lane, target):
    """A message delivered to a key account while its first keyed rebuild runs, then the
    same search over JMAP and IMAP (review A9). Filler mail makes the rebuild span several
    requests; the inbound throttles are lifted for the fillers and restored afterwards."""
    run = lane.run
    sender, recipient = run.users[O1], run.users[target][0]
    throttles = set_throttles(lane, False)
    lane.restart()
    try:
        filler = uuid.uuid4().hex[:12]
        submit(lane, sender, recipient, [plain_message(
            sender[0], recipient, f"Upgrade filler {filler} {number}",
            f"Filler message {number}.") for number in range(CONCURRENT_FILLERS)],
               f"{lane.name}: {target}'s fillers")
        deadline = time.monotonic() + 600
        while lane.server.jmap("x:QueuedMessage/query", {}).get("ids"):
            expect(time.monotonic() < deadline, f"{lane.name}: the fillers stayed queued")
            time.sleep(1)
        lane.log(f"{lane.name}: {target}: {CONCURRENT_FILLERS} filler messages delivered "
                 "before its first keyed request")
        token = uuid.uuid4().hex[:12]
        condition = {"subject": token}
        # The first keyed request runs the rebuild; the delivery is made while it runs, and
        # its commit (the queue empty again) is compared with the request's end.
        first = {}

        def first_query():
            try:
                first["answer"] = lane.mail.query(target, target, condition)
            except BaseException as error:  # noqa: BLE001 (re-raised below)
                first["error"] = error
        thread = threading.Thread(target=first_query, daemon=True)
        thread.start()
        submit(lane, sender, recipient, [plain_message(
            sender[0], recipient, f"Upgrade concurrent {token}", "Delivered mid-rebuild.")],
               f"{lane.name}: {target}'s concurrent delivery")
        deadline = time.monotonic() + 600
        while lane.server.jmap("x:QueuedMessage/query", {}).get("ids"):
            expect(time.monotonic() < deadline, f"{lane.name}: the delivery stayed queued")
            time.sleep(0.05)
        overlap = thread.is_alive()
        thread.join(lane.args.rebuild_bound)
        expect(not thread.is_alive(), f"{lane.name}: {target}'s first keyed query did not "
               "answer within the rebuild bound")
        if "error" in first:
            raise first["error"]
        answers = [{"ids": (first["answer"] or (None,))[0], "visible": False}]
        new_id, deadline = None, time.monotonic() + lane.args.rebuild_bound
        while True:
            ((name, listed),) = lane.mail.calls(target, [("Email/get", {
                "accountId": lane.mail.account_of(target), "ids": None,
                "properties": ["subject"]})])
            expect(name == "Email/get", f"{lane.name}: {target}'s keyed Email/get answered "
                   f"{name}")
            found = [email["id"] for email in listed.get("list") or []
                     if email.get("subject") == f"Upgrade concurrent {token}"]
            expect(len(found) <= 1, f"{lane.name}: {target} holds {len(found)} copies")
            new_id = found[0] if found else new_id
            answer = lane.mail.query(target, target, condition)
            answers.append({"ids": None if answer is None else answer[0],
                            "visible": bool(found)})
            if found and answer is not None:
                break
            expect(time.monotonic() < deadline, f"{lane.name}: {target}'s concurrent "
                   "delivery was not served within the rebuild bound")
            time.sleep(0.2)
    finally:
        set_throttles(lane, throttles)
    summary = concurrent_verdict(answers, new_id, overlap)
    connection = imap_session(lane.server, run.users[target])
    try:
        status, _ = connection.select("INBOX")
        expect(status == "OK", f"{lane.name}: {target}'s IMAP SELECT answered {status}")
        uids = imap_search(connection, f'SUBJECT "{token}"', f"{lane.name}: {target}")
        expect(len(uids) == 1, f"{lane.name}: {target}'s IMAP SEARCH found {len(uids)} "
               "messages for the concurrent delivery")
    finally:
        imap_close(connection)
    lane.record.setdefault("observations", {})[f"{lane.name} concurrent delivery"] = summary
    lane.log(f"{lane.name}: {target}: concurrent delivery: the first keyed query was "
             f"{'unavailable' if answers[0]['ids'] is None else 'served'}; the delivery "
             "committed while it ran: overlap observed: "
             f"{'yes' if summary['overlap'] else 'no'}; {summary['unavailable']} unavailable "
             f"answers in {summary['answers']} ({summary['unavailable_after']} after it was "
             "listed), then served exactly the new message over JMAP and IMAP")


def lane_untouched(lane):
    lane.start()
    concurrent_delivery(lane, K3)
    states = {target: keyed_rebuild(lane, target) for target in KEY_ACCOUNTS}
    lane.restart()
    for target, state in states.items():
        continuity(lane, target, state)
    lane.stop()
    inspection = lane.inspect()
    for target in KEY_ACCOUNTS:
        expect_rebuilt(lane, inspection, target)
    lane.log(f"{lane.name}: offline: K1, K2 and K3 hold version 2 manifests without their "
             "version 1 links")


def grant_masked_permissions(lane):
    """The operator's step after the role-update start (CHANGELOG-fork.md, Default roles):
    the role update does not add the five masked-address permissions, which a
    `0.4.0-beta.1` store's roles never held, so the administrator adds them to the default
    user roles through the registry."""
    server = lane.server
    missing = upgrade_matrix.missing_masked_permissions(server)
    lane.log(f"{lane.name}: after the role update the default user role lacks "
             f"{', '.join(missing) or 'none'} of the masked-address permissions")
    expect(missing == list(upgrade_matrix.MASKED_PERMISSIONS),
           f"{lane.name}: the default user role held masked-address permissions before the "
           "operator's step")
    for role_id, enabled in upgrade_matrix.default_user_roles(server):
        enabled.update({name: True for name in upgrade_matrix.MASKED_PERMISSIONS})
        lane.run.step(f"{lane.name}: add the masked-address permissions to role {role_id}",
                      server.update, "Role", role_id, {"enabledPermissions": enabled})
    expect(not upgrade_matrix.missing_masked_permissions(server),
           f"{lane.name}: the masked-address permissions did not read back")
    roles = default_roles(server)
    gained = check_role_update(lane.run.lane_roles or lane.record["roles"], roles, updated=True)
    expect(set(gained) == set(upgrade_matrix.MASKED_PERMISSIONS),
           f"{lane.name}: the operator's step changed more than the five permissions")
    lane.run.lane_roles = roles
    lane.record.setdefault("observations", {})[f"{lane.name} masked-address permissions"] = {
        "added": list(upgrade_matrix.MASKED_PERMISSIONS)}
    lane.log(f"{lane.name}: the administrator added the five masked-address permissions to "
             "the default user role (x:Role/set); they read back")


def lane_cutover(lane):
    # Production order: the conversion and the role update on the first start, with mail
    # traffic held; the operator's masked-address step; then the operator's reindex before
    # any keyed login.
    lane.start(STALWART_CONVERT_LEGACY_VACATION="apply",
               STALWART_UPDATE_ROLE_PERMISSIONS="true")
    grant_masked_permissions(lane)
    reindex(lane, (O1, K1, K2))
    positive_control(lane)
    lane.stop()
    inspection = lane.inspect()
    expect_reset(lane, inspection, K1)
    expect_reset(lane, inspection, K2)
    lane.log(f"{lane.name}: offline: K1's and K2's field 152 and version 1 links are gone")
    lane.start()
    states = {target: keyed_rebuild(lane, target) for target in (K1, K2)}
    lane.restart()
    for target, state in states.items():
        continuity(lane, target, state)
    lane.stop()


# The plan's deterministic version 1 destroying marker (Copy A; review A2): a disposable store
# of its own with RocksDB metadata and filesystem blobs, written by the released writer. The
# content head's file is made unreadable while the writer is stopped, so the writer's reset
# commits its destroying marker (its fence) and then fails to open the head to follow the
# predecessor links: a transient error, the task retried. The candidate retries it.
DESTROYING_LANE = "v1-destroying"
DESTROYING_DOMAIN = "destroying.test"
DESTROYING_MESSAGES = 3
# The disposable store's task retry delay (`x:TaskManager`'s `FixedDelay`, milliseconds), so
# the candidate's retry is due within the lane.
DESTROYING_RETRY_MS = 10000
# encodify's `STALWART` base32 alphabet, unpadded: a filesystem blob's file name.
STALWART_BASE32 = "abcdefghijklmnopqrstuvwxyz792013"


def fs_blob_path(blobs, digest, depth=2):
    """`FsStore::build_path` (`crates/store/src/backend/fs/mod.rs`, the same in both
    releases): one directory per leading byte of the hash, in unpadded lowercase hex, up to
    the store's depth, then the hash in the `STALWART` base32."""
    raw = bytes.fromhex(digest)
    path = Path(blobs)
    for byte in raw[:depth]:
        path = path / f"{byte:x}"
    bits, value, name = 0, 0, []
    for byte in raw:
        value, bits = (value << 8) | byte, bits + 8
        while bits >= 5:
            bits -= 5
            name.append(STALWART_BASE32[(value >> bits) & 31])
    if bits:
        name.append(STALWART_BASE32[(value << (5 - bits)) & 31])
    return path / "".join(name)


def expect_v1_index_head(inspection, number):
    """The account's version 1 index manifest, its content head and its links."""
    head = inspection["heads"].get(number) or {}
    links = inspection["links"].get(number, set())
    expect(inspection["field152"].get(number) == 1 and head.get("kind") == "index",
           "the destroying fixture's key account holds no version 1 index manifest")
    expect(head.get("content") is not None and head["content"] in links,
           "the destroying fixture's manifest has no linked content head")
    return head["content"], set(links)


def expect_v1_marker(inspection, number, content, links):
    """After the refused read: a version 1 destroying marker that still names the content
    head, and every old link kept (the unlink set was never resolved)."""
    head = inspection["heads"].get(number) or {}
    expect(inspection["field152"].get(number) == 1 and head.get("kind") == "destroying",
           "the writer's reset left no version 1 destroying marker")
    expect(head.get("content") == content, "the destroying marker does not name the content "
           "head")
    expect(inspection["links"].get(number, set()) == links,
           "the writer's failed reset changed the account's links")


def read_refused(task):
    """True once the reset task is retried for the refused read; False while it is pending.
    Anything else (a failure, a stall, another error) fails."""
    status = task.get("status") or {}
    kind = status.get("@type")
    if kind == "Pending":
        return False
    reason = str(status.get("failureReason", ""))
    expect(kind == "Retry" and "store.filesystem-error" in reason
           and "Permission denied" in reason,
           f"the writer's reset ended {kind} without the transient read error")
    return True


def expect_cleared(inspection, number):
    expect(number not in inspection["field152"], "the candidate's retry left field 152")
    expect(not inspection["links"].get(number), "the candidate's retry left the old links")


def lane_destroying(run):
    """The plan's v1 destroying marker: writer, refused read, offline marker, candidate retry."""
    expect(os.geteuid() != 0, f"{DESTROYING_LANE}: a withheld read permission binds only a "
           "server that does not run as root")
    root = run.work / "destroying" / "state"
    root.mkdir(mode=0o700)
    blobs = root / "blobs"
    writer = fresh_store.FreshServer(run.args.old_binary, root)
    writer.redactor = run.redactor
    run.redactor.credentials(*writer.admin)
    run.servers.append(writer)
    users, withheld, candidate = {}, None, None
    try:
        writer.bootstrap()
        created = writer.jmap("x:BlobStore/set", {"create": {"fs": {
            "@type": "FileSystem", "path": str(blobs), "depth": 2}}})
        expect("fs" in (created.get("created") or {}), f"{DESTROYING_LANE}: the filesystem "
               "blob store was not created")
        updated = writer.jmap("x:TaskManager/set", {"update": {"singleton": {
            "strategy": {"@type": "FixedDelay", "delay": DESTROYING_RETRY_MS}}}})
        expect("singleton" in (updated.get("updated") or {}), f"{DESTROYING_LANE}: the task "
               "retry delay was not set")
        writer.restart()
        domain = writer.domain(DESTROYING_DOMAIN)
        users["sender"] = writer.account(domain, DESTROYING_DOMAIN, "d-sender", key=False)
        users["owner"] = writer.account(domain, DESTROYING_DOMAIN, "d-owner", key=True)
        registry = [item["id"] for item in writer.objects("Account")
                    if item.get("domainId") == domain and item.get("name") == "d-owner"]
        expect(len(registry) == 1, f"{DESTROYING_LANE}: the registry does not list d-owner")
        number = decode_id(registry[0])
        status, body = http(writer.url + "/jmap/session", auth=users["owner"])
        expect(status == 200, f"{DESTROYING_LANE}: the owner's session answered {status}")
        mail_id = runner.response_string(json.loads(body).get("primaryAccounts", {}),
                                         "urn:ietf:params:jmap:mail", "JMAP session")
        token = uuid.uuid4().hex[:12]
        with smtplib.SMTP_SSL("127.0.0.1", writer.smtp_port, context=tls_context(),
                              timeout=60) as smtp:
            smtp.login(*users["sender"])
            for number_ in range(DESTROYING_MESSAGES):
                expect(not smtp.sendmail(users["sender"][0], [users["owner"][0]], plain_message(
                    users["sender"][0], users["owner"][0], f"Destroying {token} {number_}",
                    "Synthetic destroying-marker fixture.")), "the owner was refused")
        deadline = time.monotonic() + 300
        while True:
            status, body = http(writer.url + "/jmap/", "POST", json.dumps({
                "using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                "methodCalls": [["Email/query", {"accountId": mail_id,
                                                 "filter": {"subject": token}}, "0"]]}),
                {"Content-Type": "application/json"}, users["owner"], timeout=60)
            ((name, result, _),) = json.loads(body)["methodResponses"]
            if name == "Email/query" and len(result.get("ids") or []) == DESTROYING_MESSAGES:
                break
            expect(time.monotonic() < deadline, f"{DESTROYING_LANE}: the writer did not serve "
                   "the owner's keyed query")
            time.sleep(1)
        run.quiesce(writer)
        writer.stop_clean()
        inspection, raw = run.inspector.inspect(root, running=False)
        run.evidence.note(f"{DESTROYING_LANE}: inspection before the reset", report=raw)
        content, links = expect_v1_index_head(inspection, number)
        path = fs_blob_path(blobs, content)
        expect(path.is_file(), f"{DESTROYING_LANE}: the content head's file is not where the "
               "filesystem store keeps it")
        mode = stat.S_IMODE(path.stat().st_mode)
        os.chmod(path, 0)
        withheld = (path, mode)
        expect(path.exists() and not os.access(path, os.R_OK),
               f"{DESTROYING_LANE}: the content head's file is still readable")
        run.log(f"{DESTROYING_LANE}: the writer's version 1 index holds a content head and "
                f"{len(links)} links; its file's read permission is withheld, its path visible")
        writer.start(recovery=False)
        due = rfc3339(utcnow())
        created = writer.jmap("x:Task/set", {"create": {"reset": {
            "@type": "AccountMaintenance", "accountId": registry[0],
            "maintenanceType": "reindex", "status": {"@type": "Pending", "due": due}}}})
        task_id = ((created.get("created") or {}).get("reset") or {}).get("id")
        expect(isinstance(task_id, str), f"{DESTROYING_LANE}: the reset task was not created")
        deadline = time.monotonic() + 120
        while True:
            tasks = writer.jmap("x:Task/get", {"ids": [task_id]}).get("list") or []
            expect(len(tasks) == 1, f"{DESTROYING_LANE}: the reset task ended under the writer")
            if read_refused(tasks[0]):
                break
            expect(time.monotonic() < deadline, f"{DESTROYING_LANE}: the writer did not run "
                   "the reset")
            time.sleep(0.5)
        writer.stop_clean()
        inspection, raw = run.inspector.inspect(root, running=False)
        run.evidence.note(f"{DESTROYING_LANE}: inspection after the refused read", report=raw)
        expect_v1_marker(inspection, number, content, links)
        run.log(f"{DESTROYING_LANE}: the writer's reset was retried after the transient read "
                f"error (store.filesystem-error); offline: a version 1 destroying marker names "
                f"the content head and the {len(links)} old links are kept")
        os.chmod(path, mode)
        withheld = None
        expect(os.access(path, os.R_OK), f"{DESTROYING_LANE}: the permission was not restored")
        shutil.move(str(root / "server.log"),
                    str(run.work / "server-logs" / "writer-destroying.log"))
        record = {"ports": {"http": writer.http_port, "imap": writer.imap_port,
                            "smtp": writer.smtp_port}}
        candidate = LaneServer(run.args.candidate_binary, root, record, writer.admin,
                               run.redactor, run.work / "server-logs", DESTROYING_LANE)
        run.servers.append(candidate)
        candidate.start()
        deadline = time.monotonic() + 300
        while True:
            answer = candidate.jmap("x:Task/get", {"ids": [task_id]})
            tasks = answer.get("list") or []
            if not tasks and task_id in (answer.get("notFound") or []):
                break
            kind = ((tasks[0] if tasks else {}).get("status") or {}).get("@type")
            expect(kind in ("Pending", "Retry"), f"{DESTROYING_LANE}: the candidate's retry "
                   f"ended {kind}")
            expect(time.monotonic() < deadline, f"{DESTROYING_LANE}: the candidate did not "
                   "complete the reset")
            time.sleep(0.5)
        run.quiesce(candidate)
        candidate.stop_clean()
        inspection, raw = run.inspector.inspect(root, running=False)
        run.evidence.note(f"{DESTROYING_LANE}: inspection after the candidate's retry",
                          report=raw)
        expect_cleared(inspection, number)
        run.record["destroying"] = {"account": number, "links": len(links), "cleared": True}
        run.log(f"{DESTROYING_LANE}: the candidate retried the reset: the marker and the "
                f"{len(links)} old links are cleared")
    finally:
        if withheld is not None:
            os.chmod(*withheld)
        for server in (candidate, writer):
            if server is not None:
                server.close()
                if server in run.servers:
                    run.servers.remove(server)
        shutil.rmtree(run.work / "destroying", ignore_errors=True)


LANES = {"gate": lane_gate, "untouched-v1": lane_untouched, DESTROYING_LANE: lane_destroying,
         "cutover": lane_cutover}


# Copy B (part B1): the seed's additions and the production lane.

OWNER, GRANTEE, PLAIN = (f"base-{name}" for name in (fresh_store.ALPHA, fresh_store.BETA,
                                                     fresh_store.ORDINARY))
PRODUCTION_KEYS = (OWNER, GRANTEE)
PRODUCTION_ACCOUNTS = (PLAIN, OWNER, GRANTEE)
OAUTH_KINDS = ("normal", "inside", "outside")
OAUTH_SCOPE = ("urn:ietf:params:oauth:scope:calendars urn:ietf:params:oauth:scope:mail "
               "offline_access")
PKCE_CHALLENGE = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
PKCE_VERIFIER = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
JMAP_CALENDARS = ("urn:ietf:params:jmap:core", "urn:ietf:params:jmap:calendars")
CALENDARS_CAPABILITY = "urn:ietf:params:jmap:calendars"
INVITE_CALENDAR = "upgrade-invite"
SHARED_HREF = "upgrade-shared.ics"
SEEDED_COLOUR = "#5A9E3BFF"
OWNER_COLOUR = "#2E86C1FF"
GRANTEE_COLOUR = "#B5651DFF"
# The target's pending-rotation window (upstream 1.2's refresh retry window; release 6 code
# map, "refresh steps"), and the margins the harness keeps on either side of it.
RETRY_WINDOW = 60
RETRY_INSIDE = 45
RETRY_OUTSIDE = RETRY_WINDOW + 10


def new_marker(kind):
    return f"za-upgrade-{kind}-{uuid.uuid4().hex[:16]}"


def plant(run, label, kind):
    """A private marker or a positive control, kept in memory and redacted from evidence."""
    marker = new_marker(kind)
    run.production.setdefault("markers", {})[label] = marker
    run.production.setdefault("kinds", {})[label] = kind
    run.redactor.secret(marker)
    return marker


def event_ics(uid, summary, sequence=0, attendees=()):
    lines = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//Stalwart fork//upgrade store//EN",
             "BEGIN:VEVENT", f"UID:{uid}", "DTSTAMP:20261201T000000Z",
             "DTSTART:20300501T090000Z", "DTEND:20300501T100000Z", f"SUMMARY:{summary}",
             f"SEQUENCE:{sequence}", *attendees, "END:VEVENT", "END:VCALENDAR", ""]
    return "\r\n".join(lines)


def plain_message(sender, recipient, subject, body):
    return "\r\n".join([f"From: {sender}", f"To: {recipient}", f"Subject: {subject}",
                        f"Message-ID: <{uuid.uuid4().hex}@upgrade-store.test>",
                        "Date: Fri, 11 Dec 2026 09:00:00 +0000", "MIME-Version: 1.0",
                        "Content-Type: text/plain; charset=utf-8", "", body, ""]).encode()


def imap_session(server, auth):
    connection = imaplib.IMAP4_SSL("127.0.0.1", server.imap_port, ssl_context=tls_context(),
                                   timeout=60)
    try:
        connection.login(*auth)
    except imaplib.IMAP4.error:
        connection.shutdown()
        raise GateError("IMAP login refused") from None
    return connection


def imap_close(connection):
    try:
        connection.logout()
    except (imaplib.IMAP4.error, OSError):
        pass


def imap_append(server, auth, raw, label):
    connection = imap_session(server, auth)
    try:
        status, _ = connection.append("INBOX", None, None, raw)
        expect(status == "OK", f"{label}: IMAP APPEND answered {status}")
    finally:
        imap_close(connection)


def bearer(server, path, token, method="GET", body=None, headers=None):
    headers = {"Authorization": "Bearer " + token, **(headers or {})}
    return http(server.url + path, method, body, headers, timeout=60)


def json_body(raw):
    try:
        value = json.loads(raw)
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def token_call(server, fields):
    """One token endpoint call: its status and JSON object (never echoed)."""
    status, raw = http(server.url + "/auth/token", "POST", urllib.parse.urlencode(fields),
                       {"Content-Type": "application/x-www-form-urlencoded"}, timeout=60)
    return status, json_body(raw)


def refresh(run, kind, token):
    answer = token_call(run.server_now, {"grant_type": "refresh_token",
                                         "client_id": run.production["clients"][kind],
                                         "refresh_token": token})
    for name in ("access_token", "refresh_token"):
        if isinstance(answer[1].get(name), str):
            run.redactor.secret(answer[1][name])
    return answer


def sign_in(run, kind, who):
    """The released sign-in: the password step at /api/auth, then the code exchange."""
    server = run.server_now
    client = run.production["clients"][kind]
    redirect = f"https://example.org/{client}/"
    query = urllib.parse.urlencode({"response_type": "code", "client_id": client,
                                    "redirect_uri": redirect, "scope": OAUTH_SCOPE,
                                    "code_challenge": PKCE_CHALLENGE,
                                    "code_challenge_method": "S256",
                                    "state": f"upgrade-store-{kind}"})
    username, password = run.users[who]
    status, raw = http(server.url + "/api/auth", "POST", json.dumps({
        "type": "authCode", "accountName": username, "accountSecret": password,
        "query": query, "consent": True}), {"Content-Type": "application/json"}, timeout=60)
    answer = json_body(raw)
    expect(status == 200 and answer.get("type") == "authenticated"
           and isinstance(answer.get("location"), str),
           f"{kind} sign-in: /api/auth answered HTTP {status} {answer.get('type')}")
    codes = urllib.parse.parse_qs(urllib.parse.urlsplit(answer["location"]).query).get("code")
    expect(codes and len(codes) == 1, f"{kind} sign-in: the redirect carries no code")
    run.redactor.secret(codes[0])
    issued = expect_issued(token_call(server, {
        "grant_type": "authorization_code", "client_id": client, "redirect_uri": redirect,
        "code": codes[0], "code_verifier": PKCE_VERIFIER}), f"{kind} sign-in")
    for name in ("access_token", "refresh_token"):
        run.redactor.secret(issued[name])
    return issued


def bearer_session(server, token):
    """The JMAP session as a Bearer token: its HTTP status and calendar account."""
    status, raw = bearer(server, "/jmap/session", token)
    account = json_body(raw).get("primaryAccounts", {}).get(CALENDARS_CAPABILITY)
    return status, account


def calendar_events(server, headers, account, label):
    """Every event of `account` as (uid, title), over JMAP (a calendar call drains first)."""
    status, raw = http(server.url + "/jmap/", "POST", json.dumps({
        "using": list(JMAP_CALENDARS),
        "methodCalls": [
            ["CalendarEvent/query", {"accountId": account}, "q"],
            ["CalendarEvent/get", {"accountId": account, "properties": ["uid", "title"],
                                   "#ids": {"resultOf": "q", "name": "CalendarEvent/query",
                                            "path": "/ids"}}, "g"]]}),
        {"Content-Type": "application/json", **headers}, timeout=120)
    expect(status == 200, f"{label}: JMAP CalendarEvent answered HTTP {status}")
    replies = json_body(raw).get("methodResponses")
    expect(isinstance(replies, list) and len(replies) == 2
           and replies[1][0] == "CalendarEvent/get",
           f"{label}: JMAP CalendarEvent answered "
           + (str(replies[-1][1].get("type")) if isinstance(replies, list) and replies
              and isinstance(replies[-1], list) and len(replies[-1]) > 1 else "nothing"))
    events = replies[1][1].get("list")
    expect(isinstance(events, list), f"{label}: CalendarEvent/get returned no list")
    return [(event.get("uid"), event.get("title") or "") for event in events]


def basic_header(auth):
    return {"Authorization": "Basic " + base64.b64encode(":".join(auth).encode()).decode()}


def calendar_account(server, auth):
    status, raw = http(server.url + "/jmap/session", auth=auth)
    expect(status == 200, f"the JMAP session answered HTTP {status}")
    account = json_body(raw).get("primaryAccounts", {}).get(CALENDARS_CAPABILITY)
    expect(isinstance(account, str), "the JMAP session names no calendar account")
    return account


def colour_of(server, auth, path):
    status, body = http(server.url + path, "PROPFIND",
                        fresh_store.propfind(["calendar-color"]),
                        {"Depth": "0", "Content-Type": "application/xml"}, auth)
    expect(status == 207, f"PROPFIND of calendar-color answered HTTP {status}")
    return fresh_store.prop_values(body, ["calendar-color"]).get("calendar-color")


def set_colour(server, auth, path, colour, label):
    status, body = http(server.url + path, "PROPPATCH",
                        fresh_store.proppatch({"calendar-color": colour}),
                        {"Content-Type": "application/xml"}, auth)
    expect(status == 207 and not fresh_store.failed_propstat(body),
           f"{label}: PROPPATCH of calendar-color answered HTTP {status}")


def vault_api(server, auth, endpoint, **fields):
    """/api/vault/<endpoint> on `server`, as fresh_store's Gate.api does on the writer."""
    status, body = http(server.url + "/api/vault/" + endpoint, "POST",
                        json.dumps({"username": auth[0], "password": auth[1], **fields}),
                        {"Content-Type": "application/json"}, timeout=60)
    expect(status == 200, f"/api/vault/{endpoint} answered HTTP {status}")
    data = json_body(body)
    expect(data, f"/api/vault/{endpoint} returned no object")
    return data


def pin_view(pins):
    """The pins as the owner set them: address, fingerprint, time and source."""
    return sorted((pin.get("address"), pin.get("fingerprint"), pin.get("pinned_at"),
                   pin.get("source")) for pin in pins or [])


def registry_grants(server, account_registry):
    """The account's OAuth grants: {client id: grant id}. A get without ids lists only the
    caller's own, so the ids come from a query filtered by account."""
    ids = server.jmap("x:OAuthGrant/query", {"filter": {"accountId": account_registry}}).get(
        "ids")
    expect(isinstance(ids, list), "x:OAuthGrant/query returned no ids")
    found = server.jmap("x:OAuthGrant/get", {"ids": ids}).get("list") if ids else []
    expect(isinstance(found, list) and len(found) == len(ids),
           "x:OAuthGrant/get did not return every queried grant")
    grants = {}
    for grant in found:
        if grant.get("accountId") == account_registry:
            expect(grant.get("clientId") not in grants, "two grants of one client")
            grants[grant.get("clientId")] = grant["id"]
    return grants


def expect_token_grants(record, tokens, kinds, label):
    """The key owner's token record (field 153) holds exactly the grants of `kinds`."""
    production = record["production"]
    owner = production["accounts"][OWNER]["number"]
    expected = sorted(production["grants"][kind]["number"] for kind in kinds)
    found = tokens.get(owner, [])
    expect(found == expected, f"{label}: the key owner's token record holds grants {found}, "
           f"expected {expected} ({', '.join(sorted(kinds)) or 'none'})")


def validate_production(record):
    production = record.get("production")
    expect(isinstance(production, dict), "the seed's record lacks production")
    for target in PRODUCTION_ACCOUNTS:
        account = production.get("accounts", {}).get(target, {})
        for key in ("address", "registry", "mail", "number"):
            expect(account.get(key) is not None, f"production.accounts.{target}.{key} missing")
    for target in PRODUCTION_KEYS:
        keys = production.get("keys", {}).get(target, {})
        for key in ("message", "email_state"):
            expect(keys.get(key) is not None, f"production.keys.{target}.{key} missing")
    for kind in OAUTH_KINDS:
        grant = production.get("grants", {}).get(kind, {})
        expect(grant.get("id") and type(grant.get("number")) is int,
               f"production.grants.{kind} missing")
    for section, keys in (("shared", ("uid", "path")), ("invite", ("uid",)),
                          ("app_password", ("credential_id",)), ("pins", ("count",))):
        for key in keys:
            expect(production.get(section, {}).get(key) is not None,
                   f"production.{section}.{key} missing")


def seed_production(run):
    """Copy B's additions under the writer, through real protocols only: private mail of the
    key accounts, positive controls of the ordinary ones, a pin, the owner's event and colour
    in the shared calendar with the grant raised to edit, an app password, three browser grants
    and, last, an invitation the attendee has not drained."""
    server, base = run.server, run.base
    run.server_now = server
    prod = run.production
    accounts = {}
    registry = {obj.get("name"): obj for obj in server.objects("Account")
                if obj.get("domainId") == base.domain_id}
    for target in PRODUCTION_ACCOUNTS:
        name = target.removeprefix("base-")
        expect(name in registry, f"{target}: the registry does not list the account")
        accounts[target] = {"address": base.user(name)[0], "registry": registry[name]["id"],
                            "mail": base.mail_ids[name],
                            "number": decode_id(registry[name]["id"]),
                            "key": target != PLAIN}
        expect(decode_id(accounts[target]["mail"]) == accounts[target]["number"],
               f"{target}: the mail account id and the registry id differ")
    record = run.record["production"] = {"accounts": accounts}

    # Positive controls: an ordinary account's message and an ordinary account's event.
    control_mail = plant(run, "control-mail", "control")
    imap_append(server, run.users[O1], plain_message(
        f"control@{DOMAIN}", run.users[O1][0], "Upgrade store control",
        f"Ordinary control {control_mail}."), "O1's control")
    control_event = plant(run, "control-event", "control")
    path = base.calendar_path(fresh_store.ORDINARY, fresh_store.PREFS_CALENDAR)
    status, _ = base.dav(fresh_store.ORDINARY, path + "upgrade-control.ics", "PUT",
                         event_ics(uuid.uuid4().hex, f"Control {control_event}"),
                         {"Content-Type": "text/calendar"})
    expect(status == 201, f"the ordinary control event's PUT answered HTTP {status}")
    run.log("planted the positive controls: a message of O1 and an event of the base's "
            "ordinary account")

    # Each key account's private message, appended over IMAP and served by keyed search.
    keys = record["keys"] = {}
    prod["subjects"] = {}
    for target in PRODUCTION_KEYS:
        token = uuid.uuid4().hex[:12]
        run.redactor.secret(token)
        prod["subjects"][target] = token
        marker = plant(run, f"private-mail-{target.removeprefix('base-')}", "private")
        imap_append(server, run.users[target], plain_message(
            run.users[target][0], run.users[target][0], f"Upgrade store sealed {token}",
            f"Sealed message {marker}."), f"{target}'s private message")
        (ids, _), unavailable = run.mail.served(target, target, {"subject": token}, 300,
                                                f"{target} under the writer")
        expect(len(ids) == 1, f"{target}: the writer's keyed query found {len(ids)} messages")
        keys[target] = {"message": ids[0], "email_state": run.mail.email_state(target, target),
                        "unavailable_before_served": unavailable}
    run.log("appended a private message per key account; keyed search served each")

    # A pin of the owner's, beside the base's two.
    found = base.api(fresh_store.ALPHA, "contacts/lookup", address=run.users[K1][0])
    fingerprint = found.get("fingerprint")
    expect(isinstance(fingerprint, str) and fingerprint, "contacts/lookup gave no fingerprint")
    pinned = base.api(fresh_store.ALPHA, "contacts/pin", address=run.users[K1][0],
                      fingerprint=fingerprint)
    expect(pinned.get("ok") is True, "contacts/pin did not succeed")
    pins = pin_view(base.api(fresh_store.ALPHA, "contacts").get("pins"))
    expect(len(pins) == 2, f"the owner holds {len(pins)} pins instead of 2")
    prod["pins"] = pins
    record["pins"] = {"count": len(pins)}
    run.log("pinned K1 for the key owner, who now holds two pins")

    # The owner's event in the shared calendar, its personal colour, and an edit grant.
    shared = base.calendar_path(fresh_store.ALPHA, fresh_store.SHARED_CALENDAR)
    uid = uuid.uuid4().hex
    marker = plant(run, "private-shared", "private")
    status, _ = base.dav(fresh_store.ALPHA, shared + SHARED_HREF, "PUT",
                         event_ics(uid, f"Shared {marker}"), {"Content-Type": "text/calendar"})
    expect(status == 201, f"the owner's shared event PUT answered HTTP {status}")
    set_colour(server, run.users[OWNER], shared, SEEDED_COLOUR, "the owner's colour")
    expect(colour_of(server, run.users[OWNER], shared) == SEEDED_COLOUR,
           "the writer does not read back the owner's colour")
    base.grant("edit")
    record["shared"] = {"uid": uid, "path": shared}
    run.log("the owner's event and colour in the shared calendar; the grantee's grant raised "
            "to edit")

    # An app password on the key owner, checked by an IMAP login.
    created = base.api(fresh_store.ALPHA, "app-password", description="Upgrade store client")
    app_password = created.get("app_password")
    expect(isinstance(app_password, str) and app_password, "app-password returned no secret")
    run.redactor.secret(app_password)
    prod["app_password"] = app_password
    record["app_password"] = {"credential_id": created.get("credential_id")}
    imap_close(imap_session(server, (run.users[OWNER][0], app_password)))
    run.log("created an app password for the key owner; it logs in over IMAP")

    # Three browser grants of the key owner, each through its own client.
    prod["clients"] = {}
    for kind in OAUTH_KINDS:
        client = f"upgrade-store-{kind}"
        server.create("OAuthClient", {
            "clientId": client, "redirectUris": {f"https://example.org/{client}/": True},
            "scopes": {"calendars": True, "mail": True},
            "grantTypes": {"authorizationCode": True, "refreshToken": True}})
        prod["clients"][kind] = client
    prod["tokens"] = {kind: sign_in(run, kind, OWNER) for kind in OAUTH_KINDS}
    grants = registry_grants(server, accounts[OWNER]["registry"])
    record["grants"] = {}
    for kind in OAUTH_KINDS:
        grant = grants.get(prod["clients"][kind])
        expect(grant is not None, f"the {kind} sign-in left no grant in the registry")
        record["grants"][kind] = {"id": grant, "number": decode_id(grant)}
        status, account = bearer_session(server, prod["tokens"][kind]["access_token"])
        expect(status == 200 and account, f"the {kind} access token answered HTTP {status}")
    account = bearer_session(server, prod["tokens"]["normal"]["access_token"])[1]
    events = calendar_events(server, {"Authorization": "Bearer "
                                      + prod["tokens"]["normal"]["access_token"]},
                             account, "the normal grant under the writer")
    expect((uid, f"Shared {marker}") in events,
           "the normal grant did not open the owner's shared event under the writer")
    run.log("three browser grants of the key owner through /api/auth and /auth/token; the "
            "normal grant opens the shared calendar's event")

    # Last: an invitation from the key owner to the key grantee, not drained. The grantee
    # makes no keyed calendar request until Copy B.
    invites = base.calendar_path(fresh_store.ALPHA, INVITE_CALENDAR)
    status, _ = base.dav(fresh_store.ALPHA, invites, "MKCALENDAR")
    expect(status == 201, f"MKCALENDAR of the invitation calendar answered HTTP {status}")
    uid = uuid.uuid4().hex
    marker = plant(run, "private-invite", "private")
    organizer = run.users[OWNER][0]
    attendee = run.users[GRANTEE][0]
    status, _ = base.dav(fresh_store.ALPHA, invites + "invite.ics", "PUT", event_ics(
        uid, f"Invitation {marker}", attendees=(
            f"ORGANIZER:mailto:{organizer}",
            f"ATTENDEE;PARTSTAT=ACCEPTED:mailto:{organizer}",
            f"ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{attendee}")),
        {"Content-Type": "text/calendar"})
    expect(status == 201, f"the invitation PUT answered HTTP {status}")
    status, body = base.dav(fresh_store.ALPHA, invites + "invite.ics")
    expect(status == 200, f"the organizer's read of the invitation answered HTTP {status}")
    statuses = re.findall(r"SCHEDULE-STATUS=([0-9.]+)", body.decode(errors="replace"))
    record["invite"] = {"uid": uid, "schedule_status": statuses}
    run.log(f"the key owner invited the key grantee; the organizer's copy records schedule "
            f"status {statuses or 'none'} (observed); the grantee has not drained it")


SEED_STEPS.append(("Copy B's additions: controls, private mail, pin, shared event, app "
                   "password, browser grants and an undrained invitation", seed_production))


# Copy B's lane steps.

def vacation_check_copy(lane):
    """The clean `check` on a copy of the store before the production start (CHANGELOG
    vacation step 1); a clean check that ends in SIGABRT printed its summary and is rerun
    (Known limits)."""
    run = lane.run
    root = run.work / "lanes" / f"{lane.name}-check"
    copy_lane(run.seed_root, run.seed_root, root, run.sealed)
    server = LaneServer(run.args.candidate_binary, root, lane.record, run.admin, run.redactor,
                        run.work / "server-logs", f"{lane.name}-check")
    run.servers.append(server)
    try:
        for attempt in (1, 2):
            status, output = server.preflight({"STALWART_CONVERT_LEGACY_VACATION": "check"})
            summary = vacation_outcome(output, "check")
            expect(summary["conflicts"] == 0, f"{lane.name}: the check reported {summary}")
            lane.log(f"{lane.name}: vacation check on a copy (attempt {attempt}): exit "
                     f"{status}, {summary}")
            if status == 0:
                return summary
            expect(status == -signal.SIGABRT and attempt == 1,
                   f"{lane.name}: the clean vacation check exited {status}")
    finally:
        server.close()
        run.servers.remove(server)
        shutil.rmtree(root, ignore_errors=True)
    raise GateError(f"{lane.name}: the vacation check did not complete")


def production_rebuild(lane, target):
    """A base key account's one keyed rebuild: unavailable until served, its private message,
    and one cannotCalculateChanges from the writer's state."""
    keys = lane.record["production"]["keys"][target]
    token = lane.run.production["subjects"][target]
    (ids, _), unavailable = lane.mail.served(target, target, {"subject": token},
                                             lane.args.rebuild_bound, f"{lane.name}: {target}")
    expect(ids == [keys["message"]], f"{lane.name}: {target}'s first served query returned "
           f"{ids} instead of the recorded message")
    state = lane.mail.email_state(target, target)
    name, result = lane.mail.changes(target, target, keys["email_state"])
    expect(name == "error" and result.get("type") == "cannotCalculateChanges",
           f"{lane.name}: {target}'s Email/changes from the writer's state answered {name} "
           f"{result.get('type')}")
    lane.log(f"{lane.name}: {target}: served after {unavailable} unavailable answers; the "
             "writer's state answers cannotCalculateChanges")
    return state


def production_continuity(lane, target, state):
    """After a restart the first served state still answers Email/changes (Copy B changes
    these accounts' mail in between, so changes are allowed; a second boundary is not)."""
    name, result = lane.mail.changes(target, target, state)
    expect(name == "Email/changes", f"{lane.name}: {target}'s Email/changes from the first "
           f"served state answered {name} {result.get('type')} after the restart")
    lane.log(f"{lane.name}: {target}: no second boundary across the restart")


def imap_search(connection, criteria, label, bound=120):
    """UID SEARCH, repeated while a key account's index is not yet current."""
    deadline = time.monotonic() + bound
    while True:
        try:
            status, data = connection.uid("SEARCH", criteria)
        except imaplib.IMAP4.error:
            status, data = "NO", [b""]
        if status == "OK":
            return [int(uid) for uid in (data[0] or b"").split()]
        expect(time.monotonic() < deadline, f"{label}: IMAP SEARCH answered {status}")
        time.sleep(1)


def imap_read_edit(lane, auth, criteria, marker, label):
    """Search, read and flag one message over IMAP: the read holds `marker`."""
    connection = imap_session(lane.server, auth)
    try:
        status, _ = connection.select("INBOX")
        expect(status == "OK", f"{label}: IMAP SELECT answered {status}")
        uids = imap_search(connection, criteria, label)
        expect(len(uids) == 1, f"{label}: IMAP SEARCH found {len(uids)} messages")
        status, data = connection.uid("FETCH", str(uids[0]), "(BODY.PEEK[])")
        raw = b"".join(part[1] for part in data if isinstance(part, tuple))
        expect(status == "OK" and marker.encode() in raw,
               f"{label}: IMAP FETCH did not return the message")
        status, _ = connection.uid("STORE", str(uids[0]), "+FLAGS", "(\\Flagged)")
        expect(status == "OK", f"{label}: IMAP STORE answered {status}")
        status, data = connection.uid("FETCH", str(uids[0]), "(FLAGS)")
        expect(status == "OK" and b"\\Flagged" in b"".join(
            part if isinstance(part, bytes) else part[0] for part in data if part),
               f"{label}: the flag did not read back")
    finally:
        imap_close(connection)


def production_mail(lane):
    """Ordinary and key read, search, edit and delivery through real clients; the key owner's
    read and edit use the app password created under the writer."""
    run, prod = lane.run, lane.run.production
    imap_read_edit(lane, (run.users[OWNER][0], prod["app_password"]),
                   f'SUBJECT "{prod["subjects"][OWNER]}"', prod["markers"]["private-mail-keyalpha"],
                   f"{lane.name}: the key owner with the old app password")
    imap_read_edit(lane, run.users[O1], 'SUBJECT "Upgrade store control"',
                   prod["markers"]["control-mail"], f"{lane.name}: O1")
    lane.log(f"{lane.name}: the old app password reads, searches and flags the key owner's "
             "private message over IMAP; O1 does the same with its control message")
    # The key grantee's private message over JMAP, keyed (Basic).
    target = GRANTEE
    ids, _ = lane.mail.served(target, target, {"subject": prod["subjects"][target]}, 120,
                              f"{lane.name}: {target}")[0]
    status, raw = http(lane.server.url + "/jmap/", "POST", json.dumps({
        "using": list(JMAP_MAIL), "methodCalls": [["Email/get", {
            "accountId": lane.mail.account_of(target), "ids": ids,
            "properties": ["id", "bodyValues", "textBody"], "fetchTextBodyValues": True}, "0"]]}),
        {"Content-Type": "application/json"}, run.users[target], timeout=60)
    expect(status == 200 and prod["markers"]["private-mail-keybeta"].encode() in raw,
           f"{lane.name}: {target}'s keyed Email/get did not return its message")
    ((name, result),) = lane.mail.calls(target, [("Email/set", {
        "accountId": lane.mail.account_of(target),
        "update": {ids[0]: {"keywords/$flagged": True}}})])
    expect(name == "Email/set" and ids[0] in (result.get("updated") or {}),
           f"{lane.name}: {target}'s keyword edit answered {name}")
    lane.log(f"{lane.name}: the key grantee reads and flags its private message over JMAP")
    # Delivery after the upgrade, to ordinary and key accounts (no private marker: the SMTP
    # queue keeps the message in the clear until its blob purge).
    token = uuid.uuid4().hex[:12]
    recipients = [run.users[target][0] for target in (PLAIN, OWNER, GRANTEE)]
    sender = run.users[PLAIN]
    try:
        with smtplib.SMTP_SSL("127.0.0.1", lane.server.smtp_port, context=tls_context(),
                              timeout=60) as smtp:
            smtp.login(*sender)
            refused = smtp.sendmail(sender[0], recipients, plain_message(
                sender[0], ", ".join(recipients), f"Upgrade delivery {token}",
                "Delivered after the upgrade."))
    except (smtplib.SMTPException, OSError) as error:
        raise GateError(f"SMTP submission failed: {type(error).__name__}") from None
    expect(not refused, "SMTP submission refused a recipient")
    deadline = time.monotonic() + 180
    while True:
        found = lane.mail.query("admin", PLAIN, {"subject": token})
        expect(found is not None, f"{lane.name}: the ordinary account's query was unavailable")
        if len(found[0]) == 1:
            break
        expect(time.monotonic() < deadline,
               f"{lane.name}: the ordinary account's delivery was not found")
        time.sleep(1)
    for target in PRODUCTION_KEYS:
        while True:
            (ids, _), _ = lane.mail.served(target, target, {"subject": token}, 180,
                                           f"{lane.name}: {target}'s delivery")
            expect(len(ids) <= 1, f"{lane.name}: {target} found {len(ids)} delivered messages")
            if ids:
                break
            expect(time.monotonic() < deadline,
                   f"{lane.name}: {target}'s keyed search did not find the delivery")
            time.sleep(1)
    lane.log(f"{lane.name}: a message delivered after the upgrade is found by the ordinary "
             "account and by both key accounts' keyed search")


def production_invitation(lane):
    """The old invitation, applied exactly once by the attendee's drain (its first keyed
    calendar request), and not again by a second one."""
    run = lane.run
    uid = lane.record["production"]["invite"]["uid"]
    marker = run.production["markers"]["private-invite"]
    account = calendar_account(lane.server, run.users[GRANTEE])
    for attempt in ("first", "second"):
        events = calendar_events(lane.server, basic_header(run.users[GRANTEE]), account,
                                 f"{lane.name}: the attendee's {attempt} calendar request")
        expect_applied_once([event_uid for event_uid, _ in events], uid,
                            f"{lane.name}: after the attendee's {attempt} drain")
        expect((uid, f"Invitation {marker}") in events,
               f"{lane.name}: the attendee does not read the invitation's title")
    lane.log(f"{lane.name}: the attendee's drain applied the invitation sealed under the "
             "writer exactly once; a second request did not apply it again")


def production_grants(lane):
    """The seeded browser grants under the target: a refresh opening the same encrypted
    calendar, and a retry inside and outside the 60-second pending-rotation window."""
    run, prod, record = lane.run, lane.run.production, lane.record["production"]
    run.server_now = lane.server
    shared_uid = record["shared"]["uid"]
    shared_title = f"Shared {prod['markers']['private-shared']}"
    current = prod["current"] = {}

    def opens(token, label):
        status, account = bearer_session(lane.server, token)
        expect(status == 200 and account, f"{label}: the access token answered HTTP {status}")
        events = calendar_events(lane.server, {"Authorization": "Bearer " + token}, account,
                                 label)
        expect((shared_uid, shared_title) in events,
               f"{label}: the access token did not open the owner's shared event")

    refreshed = expect_issued(refresh(run, "normal", prod["tokens"]["normal"]["refresh_token"]),
                              f"{lane.name}: the normal grant's refresh")
    opens(refreshed["access_token"], f"{lane.name}: the normal grant's refreshed token")
    current["normal"] = refreshed
    lane.log(f"{lane.name}: the normal grant refreshed; its new token opens the shared "
             "calendar's event sealed under the writer")

    seeded = prod["tokens"]["inside"]["refresh_token"]
    first = refresh(run, "inside", seeded)
    rotated = time.monotonic()
    expect_issued(first, f"{lane.name}: the inside grant's refresh")
    second = refresh(run, "inside", seeded)
    elapsed = time.monotonic() - rotated
    if elapsed >= RETRY_INSIDE:
        raise HarnessError(f"the retry inside the window took {elapsed:.1f} s")
    retried = expect_retry(first, second)
    opens(retried["access_token"], f"{lane.name}: the inside retry's token")
    current["inside"] = retried
    lane.log(f"{lane.name}: the inside grant's retry {elapsed:.1f} s after its rotation "
             "returned the same refresh token; its access token opens the shared event")

    seeded = prod["tokens"]["outside"]["refresh_token"]
    first = expect_issued(refresh(run, "outside", seeded),
                          f"{lane.name}: the outside grant's refresh")
    rotated = time.monotonic()
    time.sleep(max(0.0, RETRY_OUTSIDE - (time.monotonic() - rotated)))
    elapsed = time.monotonic() - rotated
    expect_refused(refresh(run, "outside", seeded),
                   f"{lane.name}: the outside grant's replay {elapsed:.0f} s after rotation")
    expect_refused(refresh(run, "outside", first["refresh_token"]),
                   f"{lane.name}: the outside grant's rotated token after the replay")
    current["outside"] = first
    status, _ = bearer_session(lane.server, first["access_token"])
    expect(status == 401, f"{lane.name}: the replayed grant's access token answered HTTP "
           f"{status}")
    grants = registry_grants(lane.server, record["accounts"][OWNER]["registry"])
    expect(prod["clients"]["outside"] not in grants,
           f"{lane.name}: the replayed grant is still in the registry")
    lane.log(f"{lane.name}: the outside grant's replay {elapsed:.0f} s after its rotation was "
             "refused and deleted the grant: its rotated refresh and access tokens are "
             "refused")


def production_sharing(lane):
    """The same event edited by the owner and the grantee; the owner's colour set under the
    writer is lost (decision C6) and set again, and the grantee sets its own."""
    run, prod, record = lane.run, lane.run.production, lane.record["production"]
    owner, grantee = run.users[OWNER], run.users[GRANTEE]
    path, uid = record["shared"]["path"], record["shared"]["uid"]
    url = lane.server.url + path + SHARED_HREF
    status, body = http(url, auth=owner)
    expect(status == 200 and prod["markers"]["private-shared"].encode() in body,
           f"{lane.name}: the owner's read of the shared event answered HTTP {status}")
    colour = colour_of(lane.server, owner, path)
    expect(colour != SEEDED_COLOUR, f"{lane.name}: the owner's calendar colour set under the "
           "writer is still served; decision C6 records it as lost")
    lane.log(f"{lane.name}: the owner's colour set under the writer is not served (C6); "
             f"served value {colour or 'none'}")
    owner_edit = plant(run, "private-owner-edit", "private")
    status, _ = http(url, "PUT", event_ics(uid, f"Owner edit {owner_edit}", 1),
                     {"Content-Type": "text/calendar"}, owner)
    expect(status in (200, 204), f"{lane.name}: the owner's edit answered HTTP {status}")
    status, body = http(url, auth=grantee)
    expect(status == 200 and owner_edit.encode() in body,
           f"{lane.name}: the grantee's read of the owner's edit answered HTTP {status}")
    grantee_edit = plant(run, "private-grantee-edit", "private")
    status, _ = http(url, "PUT", event_ics(uid, f"Grantee edit {grantee_edit}", 2),
                     {"Content-Type": "text/calendar"}, grantee)
    expect(status in (200, 204), f"{lane.name}: the grantee's edit answered HTTP {status}")
    status, body = http(url, auth=owner)
    expect(status == 200 and grantee_edit.encode() in body,
           f"{lane.name}: the owner's read of the grantee's edit answered HTTP {status}")
    set_colour(lane.server, owner, path, OWNER_COLOUR, f"{lane.name}: the owner's colour")
    set_colour(lane.server, grantee, path, GRANTEE_COLOUR, f"{lane.name}: the grantee's colour")
    expect(colour_of(lane.server, owner, path) == OWNER_COLOUR,
           f"{lane.name}: the owner's colour did not read back")
    expect(colour_of(lane.server, grantee, path) == GRANTEE_COLOUR,
           f"{lane.name}: the grantee's colour did not read back")
    pins = pin_view(vault_api(lane.server, owner, "contacts").get("pins"))
    expect(pins == prod["pins"], f"{lane.name}: the owner's pins changed")
    lane.log(f"{lane.name}: owner and grantee edited the same event in turn; each colour is "
             "its own; the owner's pins are unchanged")


def production_revoke(lane):
    """Sharing revoked and the normal grant revoked, before the restart."""
    run, prod = lane.run, lane.run.production
    changed = vault_api(lane.server, run.users[OWNER], "shares/revoke",
                        calendar=fresh_store.SHARED_CALENDAR, address=run.users[GRANTEE][0])
    expect(changed.get("ok") is True and changed.get("changed") is True,
           f"{lane.name}: shares/revoke did not change access")
    status, _ = http(lane.server.url + "/auth/revoke", "POST", urllib.parse.urlencode({
        "client_id": prod["clients"]["normal"],
        "token": prod["current"]["normal"]["refresh_token"]}),
        {"Content-Type": "application/x-www-form-urlencoded"}, timeout=60)
    expect(status == 200, f"{lane.name}: the grant revocation answered HTTP {status}")
    lane.log(f"{lane.name}: revoked the share and the normal grant")


def production_after_restart(lane):
    run, prod, record = lane.run, lane.run.production, lane.record["production"]
    run.server_now = lane.server
    grantee = run.users[GRANTEE]
    url = lane.server.url + record["shared"]["path"]
    read, _ = http(url + SHARED_HREF, auth=grantee)
    write, _ = http(url + f"denied-{uuid.uuid4().hex}.ics", "PUT",
                    event_ics(uuid.uuid4().hex, "Denied write"),
                    {"Content-Type": "text/calendar"}, grantee)
    expect_grantee_denied(read, write, f"{lane.name}: after the revocation and restart")
    for kind in ("normal", "outside"):
        expect_refused(refresh(run, kind, prod["current"][kind]["refresh_token"]),
                       f"{lane.name}: the {kind} grant's refresh after the restart")
    status, _ = bearer_session(lane.server, prod["current"]["normal"]["access_token"])
    expect(status == 401, f"{lane.name}: the revoked grant's access token answered HTTP "
           f"{status}")
    kept = expect_issued(refresh(run, "inside", prod["current"]["inside"]["refresh_token"]),
                         f"{lane.name}: the inside grant's refresh after the restart")
    status, _ = bearer_session(lane.server, kept["access_token"])
    expect(status == 200, f"{lane.name}: the kept grant's access token answered HTTP {status}")
    grants = registry_grants(lane.server, record["accounts"][OWNER]["registry"])
    ours = {client: grant for client, grant in grants.items()
            if client in prod["clients"].values()}
    expect(ours == {prod["clients"]["inside"]: record["grants"]["inside"]["id"]},
           f"{lane.name}: the registry holds the owner's grants {sorted(ours)}")
    lane.log(f"{lane.name}: after the restart the grantee is denied, the revoked and replayed "
             "grants are refused, and the registry and the token endpoint keep only the inside "
             "grant")


def production_leak_scan(lane):
    """The stopped copy and every server log, searched for the private markers, with the
    ordinary positive controls. O1's IMAP read of its control message is traced (the lane
    servers trace at `trace`), so that control must be in a log; the key owner's read of its
    private message must not."""
    prod = lane.run.production
    leak_scans(lane, prod["markers"], prod["kinds"], log_controls=("control-mail",),
               keys=key_numbers(lane.record, (*KEY_ACCOUNTS, *PRODUCTION_KEYS)),
               ordinary=key_numbers(lane.record, (O1,)),
               required=("control-mail", "control-event"), sst_control=True)


def key_numbers(record, targets):
    return tuple(account_record(record, target)["number"] for target in targets)


def leak_scans(lane, markers, kinds, log_controls=(), keys=(), ordinary=(), required=(),
               sst_control=False):
    """The passes over the stopped copy, and every server log: the logical pass over the
    store's decoded values, the raw pass over every file of the data directory and the
    term-key pass over the search index. A private marker anywhere (a value, a file, a log or
    a term key), a positive control missing from a pass or from the logs (`log_controls`),
    a term key of a key account (`keys`) in a sealed index, an ordinary control account
    (`ordinary`) without Email term keys, a `required` control's token missing, or an
    unscanned value or region fails the gate."""
    run = lane.run
    expect(lane.server.child is None, f"{lane.name}: the leak scans need the stopped copy")
    markers_path = run.work / f"markers-{lane.name}.txt"
    descriptor = os.open(markers_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w") as out:
        for label, marker in markers.items():
            out.write(f"{label} {marker}\n")
    try:
        report, raw = run.inspector.leak_scan(lane.server.directory, False, markers_path)
        raw_report, raw_text = run.inspector.raw_scan(lane.server.directory, False,
                                                      markers_path)
        terms_report, terms_text = run.inspector.terms(lane.server.directory, False,
                                                       markers_path)
    finally:
        markers_path.unlink()
    run.evidence.note(f"{lane.name}: leak scan", report=raw)
    run.evidence.note(f"{lane.name}: raw pass", report=raw_text)
    run.evidence.note(f"{lane.name}: term keys", report=terms_text)
    logs = sorted(path for path in (run.work / "server-logs").iterdir() if path.is_file())
    log_hits = scan_logs(logs, markers)
    summary = leak_verdict(report, log_hits, kinds, log_controls)
    raw_summary = raw_verdict(raw_report, kinds, sst_control)
    terms = terms_verdict(terms_report, kinds, keys, ordinary, required)
    families = ", ".join(f"{name} {counts['values']}"
                         for name, counts in sorted(report["families"].items())
                         if counts["values"])
    hits = ", ".join(f"{label} in {family} ({counts['keys']} keys, {counts['values']} values)"
                     for (label, family), counts in sorted(report["hits"].items()))
    lane.log(f"{lane.name}: leak scan: {summary['values']} values read, none unscanned "
             f"({families}); private markers {len(kinds) - len(summary['controls'])}, "
             f"none found in the store or in {len(logs)} server logs; controls found: {hits}")
    lane.log(f"{lane.name}: log scan at tracer level {LANE_TRACE_LEVEL}: log controls found: "
             + (", ".join(f"{label} in {count} logs"
                          for label, count in sorted(summary["log_controls"].items()))
                or "none required")
             + "; no private marker in any log")
    lane.log(f"{lane.name}: term keys: {terms['keys']} keys; key accounts "
             f"{', '.join(str(n) for n in keys) or 'none'} hold no Email or Calendar term key; "
             "ordinary controls' Email term keys: "
             + ", ".join(f"account {n} {count}" for n, count in sorted(terms["ordinary"].items()))
             + "; control tokens found: "
             + ", ".join(f"{label} {count}" for label, count in sorted(terms["controls"].items()))
             + "; no private marker's token")
    file_kinds = ", ".join(f"{name} {counts['files']} files {counts['bytes']} bytes "
                           f"{counts['lz4']} LZ4 blocks {counts['frames']} zstd frames"
                           for name, counts in sorted(raw_report["kinds"].items()))
    raw_hits = ", ".join(f"{label} in {files} {kind} files"
                         for (label, kind), files in sorted(raw_report["hits"].items()))
    lane.log(f"{lane.name}: raw pass: {raw_summary['files']} files, no unscanned region "
             f"({file_kinds}); no private marker in any file; controls found: {raw_hits}"
             + ("; a control is in an SST file" if sst_control else ""))
    lane.record.setdefault("observations", {})[f"{lane.name} leak scan"] = {
        "families": report["families"], "hits": {f"{label} {family}": counts for
                                                 (label, family), counts in report["hits"].items()},
        "logs": len(logs), "log_controls": summary["log_controls"],
        "terms": {"keys": terms["keys"], "ordinary": terms["ordinary"],
                  "controls": terms["controls"]},
        "raw": {"kinds": raw_report["kinds"], "control_kinds": raw_summary["kinds"],
                "hits": {f"{label} {kind}": files
                         for (label, kind), files in raw_report["hits"].items()}}}


def lane_production(lane):
    """Copy B: every CUTOVER check, in the production order, plus the clients' checks."""
    run, record = lane.run, lane.record["production"]
    vacation_check_copy(lane)
    lane.start(STALWART_CONVERT_LEGACY_VACATION="apply",
               STALWART_UPDATE_ROLE_PERMISSIONS="true")
    grant_masked_permissions(lane)
    reindex(lane, (O1, *KEY_ACCOUNTS, *PRODUCTION_ACCOUNTS))
    positive_control(lane)
    lane.stop()
    inspection = lane.inspect()
    for target in (*KEY_ACCOUNTS, *PRODUCTION_KEYS):
        expect_reset(lane, inspection, target)
    lane.log(f"{lane.name}: offline: every key account's field 152 and version 1 links are "
             "gone after the operator's reindex")
    lane.start()
    states = {target: keyed_rebuild(lane, target) for target in KEY_ACCOUNTS}
    production = {target: production_rebuild(lane, target) for target in PRODUCTION_KEYS}
    production_mail(lane)
    production_invitation(lane)
    production_grants(lane)
    production_sharing(lane)
    production_revoke(lane)
    lane.restart()
    production_after_restart(lane)
    for target, state in states.items():
        continuity(lane, target, state)
    for target, state in production.items():
        production_continuity(lane, target, state)
    lane.stop()
    inspection = lane.inspect()
    for target in (*KEY_ACCOUNTS, *PRODUCTION_KEYS):
        expect_rebuilt(lane, inspection, target)
    tokens, raw = run.inspector.tokens(lane.server.directory, running=False)
    run.evidence.note(f"{lane.name}: token records", report=raw)
    expect_token_grants(lane.record, tokens, {"inside"}, f"{lane.name} offline")
    lane.log(f"{lane.name}: offline: every key account holds a version 2 manifest without its "
             "version 1 links; the key owner's token record holds only the inside grant")
    production_leak_scan(lane)


LANES["production"] = lane_production


def lane_matrix(lane):
    """Part B2: the final-product control matrix on a copy of its own, after the production
    order (the role update, the vacation apply, the operator's masked-address step and
    reindex), then both leak
    passes over the stopped copy with the matrix's planted markers."""
    run = lane.run
    # The passkey fixtures' relying party is https://localhost (Task 2).
    lane.server.public_origin = upgrade_passkey_masked.PUBLIC_ORIGIN
    lane.start(STALWART_CONVERT_LEGACY_VACATION="apply",
               STALWART_UPDATE_ROLE_PERMISSIONS="true")
    grant_masked_permissions(lane)
    reindex(lane, (O1, *KEY_ACCOUNTS, *PRODUCTION_ACCOUNTS))
    ports = {"pop3": runner.port(), "manageSieve": runner.port()}
    for protocol, port in ports.items():
        lane.server.create("NetworkListener", {
            "name": f"matrix-{protocol.lower()}", "protocol": protocol,
            "bind": {f"127.0.0.1:{port}": True}, "useTls": True, "implicitTls": True})
    lane.log(f"{lane.name}: added loopback POP3 and ManageSieve listeners (implicit TLS)")
    lane.restart()
    markers, kinds = {}, {}

    def plant_marker(label, kind):
        marker = new_marker(kind)
        markers[label], kinds[label] = marker, kind
        run.redactor.secret(marker)
        return marker

    scratch = run.work / "scratch" / lane.name
    scratch.mkdir(parents=True, mode=0o700)
    matrix = upgrade_matrix.Matrix(lane.server, run.args.passkey_client, scratch, lane.log,
                                   plant_marker, ports["pop3"], ports["manageSieve"])
    rows = run.step(f"{lane.name}: the control matrix", matrix.run)
    run.matrix_table = upgrade_matrix.render(rows)
    lane.record.setdefault("observations", {})["matrix"] = rows
    lane.log(f"{lane.name}: the control matrix passed, {len(rows)} rows")
    # The planted markers' delivery, indexing and tasks settle before the stop, so the
    # scans read what the server wrote for them (review A5).
    run.step(f"{lane.name}: quiesce after the matrix", run.quiesce, lane.server)
    call = lane.registry("matrix-drain")
    # The reindexed accounts' partitions and the matrix's own accounts': every listed account.
    partitions = account_partitions(lane.server)
    expect(set(target_partitions(lane.record, (O1, *KEY_ACCOUNTS, *PRODUCTION_ACCOUNTS)))
           <= set(partitions), f"{lane.name}: a reindexed account is not listed")
    drained = drain_index_queue(call, partitions, lane.args.page_size, lane.args.drain_rounds,
                                lane.args.drain_bound)
    final_total_check(call, partitions)
    lane.log(f"{lane.name}: quiesced after the matrix; Email index queue drained in "
             f"{drained['rounds']} rounds; final calculateTotal query answered total 0")
    lane.stop()
    protected = tuple(decode_id(account) for account in matrix.protected)
    leak_scans(lane, markers, kinds,
               log_controls=("matrix-control-mail", "matrix-control-event"),
               keys=key_numbers(lane.record, (*KEY_ACCOUNTS, *PRODUCTION_KEYS)) + protected,
               ordinary=key_numbers(lane.record, (O1,)) + (decode_id(matrix.ids["markers-plain"]),),
               required=("matrix-control-mail", "matrix-control-event"))


LANES["matrix"] = lane_matrix


# Part C: the legacy vacation conversion (Copy C), the negative seed, rollback (Copy D) and
# the rollback remedy. Expected outcomes: CHANGELOG-fork.md (vacation steps 1 to 4, the
# remedy table, the suppression paragraph, Rollback, the search bullet on running the old
# binary), the design's delayed-conversion fixture and rollback step, the plan's Copy C and
# Copy D, Task 7's record and Task 6's rollback remedy.

VACATION_DOMAIN = "vacation-store.test"
NEGATIVE_DOMAIN = "vacation-negative.test"
REMOTE_DOMAIN = "vacation-remote.test"
SINK_ROUTE = "vacation-sink"
CONVERT = "STALWART_CONVERT_LEGACY_VACATION"
JMAP_VACATION = ("urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail",
                 "urn:ietf:params:jmap:vacationresponse", "urn:ietf:params:jmap:sieve")
ANSWERED = f"answered@{REMOTE_DOMAIN}"
FRESH = {"recompile": f"fresh-recompile@{REMOTE_DOMAIN}",
         "converted": f"fresh-converted@{REMOTE_DOMAIN}"}
OTHER_SENDER = f"other@{REMOTE_DOMAIN}"
# The main seed's vacation accounts: label -> (key account, legacy responder enabled). The
# writer reserves the name `vacation` (ManageSieve and SieveScript/set refuse it, and refuse
# any write to the responder's script but VacationResponse/set), so the design's same-name
# user script without legacy settings cannot be written through its protocols; Task 7's
# conversion test plants it.
VACATION_ACCOUNTS = {"v-on": (False, True), "v-key-on": (True, True),
                     "v-off": (False, False), "v-key-off": (True, False),
                     "v-rules": (False, False)}
LEGACY = tuple(VACATION_ACCOUNTS)
# Ordinary accounts with a disabled legacy responder and nothing else, which only widen the
# interrupted apply's window: `apply` converts each candidate in its own transaction, so
# more candidates make a stop between two accounts' transactions likelier (review A6). They
# are converted with the rest and checked only by count.
VACATION_BULK = tuple(f"v-bulk-{number:02d}" for number in range(1, 41))
ENABLED = tuple(label for label, (_, enabled) in VACATION_ACCOUNTS.items() if enabled)
# Filing mailboxes and the subject word each account's own filing acts on.
FILING = {"v-off": ("Filed", "file-me"), "v-rules": ("Ruled", "rule-me")}
FILING_SCRIPT = 'require ["fileinto"];\r\nif header :contains "subject" "{word}" {{\r\n' \
                '  fileinto "{mailbox}";\r\n}}\r\n'
INCLUDE_SCRIPT = 'require ["include"];\r\ninclude :personal "{name}";\r\n'
# The negative seed: one account per conflict the plan names, and a clean control; label ->
# (key account, legacy responder enabled), None for an account without a responder. The
# writer allows one edit of a responder's script, a rename and then PUTSCRIPT under the new
# name, which the conversion reports as `repurposed` (checked before the source); an edited
# source under the name `vacation` (`source_mismatch`) cannot be written through the writer's
# protocols and rests on Task 7's source tests. A user script named `managed` in any case is
# `reserved_name` whatever else the account holds (external review F1): `n-include-managed`
# has a disabled responder, `n-reserved` none; `included_managed` (an include of `managed`
# with no such script) rests on Task 7's include tests.
NEGATIVE_ACCOUNTS = {"n-include-managed": (False, False), "n-edited": (False, False),
                     "n-key-included": (True, False), "n-control": (False, True),
                     "n-reserved": (False, None)}
NEGATIVE_CONFLICTS = {"n-include-managed": "reserved_name", "n-edited": "repurposed",
                      "n-key-included": "included_legacy", "n-reserved": "reserved_name"}
# The accounts that file through an include of their user script named `managed`: label ->
# (the script's name, the filing mailbox, the subject word it files on). The remedy, under the
# writer, follows CHANGELOG-fork.md's copy-first procedure (`rename_reserved`): a copy named
# `RESERVED_REMEDY`, the include re-pointed, a verification, and the old script deleted last.
# Each account holds at most three scripts against the writer's default limit of 100, so the
# copy's and the include's `PUTSCRIPT` both have a free slot.
RESERVED_FILING = {"n-include-managed": ("managed", "ManagedInclude", "managed-me"),
                   "n-reserved": ("MaNaGeD", "ReservedInclude", "reserved-me")}
RESERVED_REMEDY = "filing-rules"
EDITED_NAME = "away-edited"
NEGATIVE_LANE = "negative"
# The interrupted apply's probes: bisections of the kill delay, then random delays across
# the last bracket.
BISECTIONS = 12
PROBES = 40


def copy_root(run, label):
    """A new root for a disposable copy: its path never contains another root's."""
    return run.work / "copies" / f"{label}-{uuid.uuid4().hex}"


def copy_stopped(source_root, copy_root):
    """A disposable copy of a stopped lane store, its configuration moved into the copy.

    Lanes open only the sealed seed (`copy_lane`); this copies a state a lane produced, so a
    `check` or a killed start can run on it without changing the lane's own store.
    """
    copy_root = Path(copy_root)
    expect(not os.path.lexists(copy_root), "a copy root already exists")
    source_digest = tree_digest(source_root)
    shutil.copytree(source_root, copy_root, symlinks=True, copy_function=shutil.copy2)
    expect(tree_digest(copy_root) == source_digest,
           "a copy of a stopped lane store differs from its source")
    expect(tree_digest(source_root) == source_digest,
           "a stopped lane store changed while it was copied")
    check_unshared(source_root, copy_root)
    config_path = copy_root / "store.json"
    config = rewrite_config(json.loads(config_path.read_text()), Path(source_root), copy_root)
    check_config_paths(config, copy_root, Path(source_root))
    config_path.write_text(json.dumps(config))
    os.chmod(config_path, 0o600)
    check_copied_paths(copy_root, Path(source_root))
    return copy_root


def vacation_infrastructure(server, sink_port):
    """A loopback LMTP listener for inbound test mail, a ManageSieve listener (implicit TLS)
    for user scripts, and a relay route that sends mail for the remote test domain to the
    sink; every other route is kept. The caller restarts the server."""
    ports = {"lmtp": runner.port(), "managesieve": runner.port()}
    server.create("NetworkListener", {"name": "vacation-lmtp", "protocol": "lmtp",
                  "bind": {f"127.0.0.1:{ports['lmtp']}": True}, "useTls": False})
    server.create("NetworkListener", {"name": "vacation-managesieve",
                  "protocol": "manageSieve",
                  "bind": {f"127.0.0.1:{ports['managesieve']}": True},
                  "useTls": True, "implicitTls": True})
    server.create("MtaRoute", {"@type": "Relay", "name": SINK_ROUTE, "host": "127.0.0.1",
                               "port": sink_port, "protocol": "smtp", "implicitTls": False,
                               "allowInvalidCerts": True})
    prepend_match(server, "MtaOutboundStrategy", "route",
                  f"rcpt_domain == '{REMOTE_DOMAIN}'", f"'{SINK_ROUTE}'")
    # Upstream requires authentication on every port but 25 (`MtaStageAuth.require`); the
    # loopback LMTP listener stands for the MX that delivers inbound mail.
    prepend_match(server, "MtaStageAuth", "require", f"local_port == {ports['lmtp']}",
                  "false")
    return ports


def prepend_match(server, kind, field, condition, value):
    """A singleton's expression with one match prepended; its other matches and its else
    are kept."""
    found = server.jmap(f"x:{kind}/get", {"ids": ["singleton"]}).get("list")
    expect(isinstance(found, list) and len(found) == 1,
           f"x:{kind}/get did not return the singleton")
    expression = found[0].get(field) or {}
    matches = expression.get("match") or {}
    ordered = [matches[key] for key in sorted(matches, key=int)]
    server.update(kind, "singleton", {field: {
        "match": {str(index): item for index, item in enumerate(
            [{"if": condition, "then": value}, *ordered])},
        "else": expression.get("else")}})


def vacation_accounts(server, users, domain_name, accounts):
    """Create the accounts (a key account through the vault setup flow) and read their ids. The
    domain is created on the first call and reused on later ones."""
    domains = [obj.get("id") for obj in server.objects("Domain") if obj.get("name") == domain_name]
    domain = domains[0] if domains else server.domain(domain_name)
    created = {}
    for label, (key, _) in accounts.items():
        username, password = server.account(domain, domain_name, label, key=key)
        users[label] = (username, password)
        created[label] = {"address": username, "key": key}
    registry = {obj.get("name"): obj for obj in server.objects("Account")
                if obj.get("domainId") == domain}
    for label, account in created.items():
        expect(label in registry, f"{label}: the registry does not list the account")
        account["registry"] = registry[label]["id"]
        status, body = http(server.url + "/jmap/session", auth=users[label])
        expect(status == 200, f"JMAP session for {label} answered HTTP {status}")
        primary = json.loads(body).get("primaryAccounts", {})
        account["mail"] = runner.response_string(primary, "urn:ietf:params:jmap:mail",
                                                 "JMAP session")
        account["number"] = decode_id(account["registry"])
    return created


def new_settings(run, label, enabled, html):
    """A responder's synthetic settings, its reply subject carrying the label's marker."""
    token = uuid.uuid4().hex[:16]
    run.vacation["tokens"][label] = token
    subject = f"Away {token}"
    text = f"Synthetic upgrade vacation reply {uuid.uuid4().hex}."
    for value in (token, subject, text):
        run.redactor.secret(value)
    return {"isEnabled": enabled, "fromDate": None if enabled else "2026-12-01T09:00:00Z",
            "toDate": "2030-01-01T00:00:00Z", "subject": subject, "textBody": text,
            "htmlBody": f"<p>{text}</p>" if html else None}


def set_vacation(mail, label, settings):
    ((name, result),) = mail.calls(label, [("VacationResponse/set", {
        "accountId": mail.account_of(label), "update": {"singleton": settings}})],
        JMAP_VACATION)
    expect(name == "VacationResponse/set" and "singleton" in (result.get("updated") or {}),
           f"{label}: VacationResponse/set answered {name} {result.get('type')}")


def vacation_view(mail, label):
    """The account's vacation response: isEnabled and the five settings."""
    ((name, result),) = mail.calls(label, [("VacationResponse/get", {
        "accountId": mail.account_of(label), "ids": None})], JMAP_VACATION)
    expect(name == "VacationResponse/get" and len(result.get("list") or []) == 1,
           f"{label}: VacationResponse/get answered {name} {result.get('type')}")
    item = result["list"][0]
    return {field: item.get(field) for field in upgrade_vacation.FIELDS}


def sieve_view(server, mail, label, sources):
    """The account's scripts as [document, name, active, source digest]; the digest (of the
    source downloaded over JMAP) only for an ordinary account, else None."""
    account = mail.account_of(label)
    ((name, result),) = mail.calls(label, [("SieveScript/get", {
        "accountId": account, "ids": None,
        "properties": ["id", "name", "isActive", "blobId"]})], JMAP_VACATION)
    expect(name == "SieveScript/get" and isinstance(result.get("list"), list),
           f"{label}: SieveScript/get answered {name} {result.get('type')}")
    view = []
    for script in result["list"]:
        digest = None
        if sources:
            status, body = http(f"{server.url}/jmap/download/{account}/{script['blobId']}/"
                                "script", auth=mail.users[label], timeout=60)
            expect(status == 200, f"{label}: the script source download answered {status}")
            digest = hashlib.sha256(body).hexdigest()
        view.append([decode_id(script["id"]), script.get("name"), bool(script.get("isActive")),
                     digest])
    return sorted(view)


def mailbox_total(mail, label, mailbox):
    ((name, result),) = mail.calls(label, [("Mailbox/get", {
        "accountId": mail.account_of(label), "ids": [mailbox],
        "properties": ["id", "totalEmails"]})])
    expect(name == "Mailbox/get" and len(result.get("list") or []) == 1,
           f"{label}: Mailbox/get answered {name} {result.get('type')}")
    return result["list"][0].get("totalEmails")


def create_mailbox(mail, label, mailbox):
    ((name, result),) = mail.calls(label, [("Mailbox/set", {
        "accountId": mail.account_of(label), "create": {"box": {"name": mailbox}}})])
    created = (result.get("created") or {}).get("box", {}).get("id")
    expect(name == "Mailbox/set" and isinstance(created, str),
           f"{label}: Mailbox/set did not create {mailbox}")
    return created


def put_scripts(port, auth, label, scripts, active=None, rename=None):
    """User scripts through ManageSieve: RENAMESCRIPT, PUTSCRIPT each (name, source), then
    SETACTIVE."""
    session = upgrade_vacation.SieveSession(port, auth[0], auth[1], f"{label} ManageSieve")
    try:
        if rename is not None:
            session.rename(*rename)
        for name, source in scripts:
            session.put(name, source)
        if active is not None:
            session.activate(active)
    finally:
        session.close()


def rename_reserved(run, server, mail, users, label):
    """The `reserved_name` remedy of CHANGELOG-fork.md (vacation step 2), on the writer while
    it serves, with the protocol calls the runbook names: 1. `GETSCRIPT` the script and
    `PUTSCRIPT` its text as `RESERVED_REMEDY`; 2. `PUTSCRIPT main`, re-pointing the include;
    3. read every script back (`LISTSCRIPTS`, `GETSCRIPT`), none still including `managed`
    in any case, and deliver a message the rule files, which must land in its mailbox; 4. only
    then `DELETESCRIPT` the old script, which is not the active one."""
    name, mailbox, word = RESERVED_FILING[label]
    ports = run.negative["record"]["vacation"]["ports"]
    box = run.negative["mailboxes"][label]
    session = upgrade_vacation.SieveSession(ports["managesieve"], *users[label],
                                            f"{label} ManageSieve")
    try:
        source = session.get(name)
        session.put(RESERVED_REMEDY, source)
        session.put("main", INCLUDE_SCRIPT.format(name=RESERVED_REMEDY))
        listed = dict(session.scripts())
        expect(RESERVED_REMEDY in listed and name in listed and listed.get("main") is True,
               f"{label}: the scripts after the copy are not the old script, its copy and the "
               "active main")
        expect(session.get(RESERVED_REMEDY) == source,
               f"{label}: the copy does not read back as the old script's text")
        stale = [script for script in listed
                 if upgrade_vacation.includes_name(session.get(script), "managed")]
        expect(not stale, f"{label}: {len(stale)} scripts still include `managed`")
        before = mailbox_total(mail, label, box)
        deliver(run, server, ports["lmtp"], users, label, OTHER_SENDER,
                f"Negative copied {word}")
        after = mailbox_total(mail, label, box)
        expect(after == before + 1,
               f"{label}: the copied filing rule did not file a message under the writer "
               f"({before} then {after} in {mailbox})")
        expect(listed[name] is False, f"{label}: the script to delete is the active one")
        session.delete(name)
        remaining = dict(session.scripts())
        expect(name not in remaining and remaining.get("main") is True
               and RESERVED_REMEDY in remaining,
               f"{label}: the scripts after the delete are not the copy and the active main")
    finally:
        session.close()


def wait_queue(server, bound=180):
    """Until the SMTP queue reads empty twice: local delivery and every relayed reply done."""
    deadline = time.monotonic() + bound
    empty = 0
    while True:
        ids = server.jmap("x:QueuedMessage/query", {}).get("ids")
        empty = empty + 1 if not ids else 0
        if empty >= 2:
            return
        expect(time.monotonic() < deadline,
               f"the queue still held {len(ids or [])} messages after {bound} seconds")
        time.sleep(0.5)


def deliver(run, server, port, users, label, sender, subject):
    upgrade_vacation.lmtp_deliver(port, sender, users[label][0], subject)
    wait_queue(server)


def reply_round(run, server, port, users, plan, phase, enabled):
    """Each (responder, sender kind, sender, deliveries) of `plan`, one message at a time:
    the replies relayed to the sink per responder and sender, and nothing else relayed."""
    rows = []
    for label, kind, sender, count in plan:
        before = len(run.sink.snapshot())
        for number in range(count):
            deliver(run, server, port, users, label, sender,
                    f"Vacation fixture {phase} {kind} {number}")
        relayed = run.sink.snapshot()[before:]
        mine = sum(1 for recipients, who in relayed if who == label and sender in recipients)
        expect(mine == len(relayed), f"{phase}: {len(relayed) - mine} unexpected messages "
               f"reached the sink after {label}'s deliveries")
        rows.append({"phase": phase, "responder": label, "enabled": label in enabled,
                     "sender": kind, "deliveries": count, "replies": mine})
        run.log(f"{phase}: {label} ({'enabled' if label in enabled else 'disabled'}), "
                f"{kind} sender: {count} deliveries, {mine} replies")
    return rows


def phase_plan(phase):
    """The deliveries of one phase: an answered and (after the writer) a fresh sender to
    each enabled responder twice; one message to every other account."""
    plan = []
    for label in ENABLED:
        plan.append((label, "answered", ANSWERED, 2))
        if phase != "writer":
            plan.append((label, "fresh", FRESH[phase], 2))
    for label in VACATION_ACCOUNTS:
        if label not in ENABLED:
            plan.append((label, "answered", ANSWERED, 1))
    return plan


def filing_round(run, server, port, users, mail, mailboxes, phase, labels):
    """One filing message to each account of `labels`: the count of its filing mailbox."""
    totals = {}
    relayed = len(run.sink.snapshot())
    for label in labels:
        box, word = FILING[label]
        deliver(run, server, port, users, label, OTHER_SENDER, f"Vacation {phase} {word}")
        totals[label] = mailbox_total(mail, label, mailboxes[label])
    expect(len(run.sink.snapshot()) == relayed,
           f"{phase}: a filing message to an account without an enabled responder was answered")
    run.log(f"{phase}: filing mailboxes hold " + ", ".join(
        f"{label} {FILING[label][0]} {total}" for label, total in totals.items()))
    return totals


def view_digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def writer_view(run, server, mail):
    """The rollback check's view of the store under the old binary: logins, mail and calendar
    ids and contents, the vacation responders' settings and every vacation account's scripts.
    The seed records it; a restore must read back the same."""
    view = {"started": True, "logins": [], "mail": {}, "keyed": {}}
    for label in sorted(run.users):
        status, _ = http(server.url + "/jmap/session", auth=run.users[label])
        if status == 200:
            view["logins"].append(label)
    for target in (O1, PLAIN):
        ((name, result),) = mail.calls("admin", [("Email/query", {
            "accountId": mail.account_of(target)})])
        expect(name == "Email/query", f"{target}: Email/query answered {name}")
        view["mail"][target] = sorted(result.get("ids") or [])
    for target in KEY_ACCOUNTS:
        (ids, _), _ = mail.served(target, target, FULL, 300, f"{target}'s keyed read")
        view["keyed"][target] = sorted(ids)
    for target in PRODUCTION_KEYS:
        (ids, _), _ = mail.served(target, target, {"subject": run.production["subjects"][target]},
                                  300, f"{target}'s keyed read")
        view["keyed"][target] = sorted(ids)
    shared = run.record["production"]["shared"]
    status, body = http(server.url + shared["path"] + SHARED_HREF, auth=run.users[OWNER],
                        timeout=60)
    expect(status == 200, f"the owner's shared event answered HTTP {status}")
    view["calendar"] = {"uid": shared["uid"], "digest": hashlib.sha256(body).hexdigest()}
    view["vacation"] = {label: vacation_view(mail, label) for label in LEGACY}
    view["scripts"] = {label: sieve_view(server, mail, label, not VACATION_ACCOUNTS[label][0])
                       for label in VACATION_ACCOUNTS}
    return view


def seed_vacation(run):
    """Part C's main fixture under the writer: ordinary and key accounts with an enabled and
    a disabled response, an unrelated active script that includes a user script, an account
    for a managed rule the candidate adds before the conversion, a sender answered once, and
    the include's effect on delivery; then the rollback view of the whole store."""
    server, mail = run.server, run.mail
    ports = vacation_infrastructure(server, run.sink.port)
    run.step("seed: restart the writer with the vacation listeners and route",
             server.restart)
    run.log("vacation fixture: LMTP and ManageSieve listeners on loopback; mail for "
            f"{REMOTE_DOMAIN} relays to the sink")
    accounts = vacation_accounts(server, run.users, VACATION_DOMAIN, VACATION_ACCOUNTS)
    run.record["vacation"] = {"domain": VACATION_DOMAIN, "ports": ports, "accounts": accounts}
    settings = {}
    for label in LEGACY:
        enabled = VACATION_ACCOUNTS[label][1]
        settings[label] = new_settings(run, label, enabled, html=label == "v-key-off")
        set_vacation(mail, label, settings[label])
    mailboxes = {label: create_mailbox(mail, label, box) for label, (box, _) in FILING.items()}
    put_scripts(ports["managesieve"], run.users["v-off"], "v-off", [
        ("filing", FILING_SCRIPT.format(word=FILING["v-off"][1], mailbox="Filed")),
        ("rules", INCLUDE_SCRIPT.format(name="filing"))], active="rules")
    run.log("vacation fixture: responses set on v-on, v-key-on (enabled) and v-off, v-key-off, "
            "v-rules (disabled); v-off's active script includes its filing script")
    bulk = vacation_accounts(server, run.users, VACATION_DOMAIN,
                             {label: (False, False) for label in VACATION_BULK})
    run.record["vacation"]["accounts"].update(bulk)
    for label in VACATION_BULK:
        set_vacation(mail, label, new_settings(run, label, False, html=False))
    run.record["vacation"]["bulk"] = len(bulk)
    run.log(f"vacation fixture: {len(bulk)} more ordinary accounts with a disabled legacy "
            "response, to widen the interrupted apply's window")
    views = {label: vacation_view(mail, label) for label in LEGACY}
    for label in LEGACY:
        expect(views[label] == settings[label],
               f"{label}: the writer's VacationResponse/get differs from what was set")
    rows = reply_round(run, server, ports["lmtp"], run.users, phase_plan("writer"), "writer",
                       ENABLED)
    upgrade_vacation.suppression_verdict(rows)
    totals = filing_round(run, server, ports["lmtp"], run.users, mail, mailboxes, "writer",
                          ("v-off",))
    expect(totals == {"v-off": 1}, "the writer did not file through the included script")
    scripts = {label: sieve_view(server, mail, label, not VACATION_ACCOUNTS[label][0])
               for label in VACATION_ACCOUNTS}
    for label in LEGACY:
        names = [name for _, name, _, _ in scripts[label]]
        expect(names.count("vacation") == 1, f"{label}: the writer holds no vacation script")
    run.vacation.update(settings=views, mailboxes=mailboxes, writer_rows=rows,
                        scripts=scripts, totals=totals)
    rollback = writer_view(run, server, mail)
    expect(rollback["logins"] == sorted(run.users), "a seeded account could not log in")
    run.vacation["rollback"] = rollback
    run.record["vacation"].update(
        mailboxes=mailboxes, totals=totals, writer_replies=rows,
        scripts=scripts, settings={label: view_digest(view) for label, view in views.items()},
        rollback={key: view_digest(value) for key, value in rollback.items()})
    run.log("vacation fixture: the writer answered each enabled responder's sender once and "
            "suppressed the repeat; the rollback view is recorded (digests only)")


SEED_STEPS.append(("part C's vacation fixture: responders, scripts, an answered sender and "
                   "the rollback view", seed_vacation))


def seed_negative(run):
    """The negative seed under the writer, on a store of its own: one account per conflict
    (a user script named `managed` that the active script includes, with a disabled
    responder and, in mixed case, without one; a responder's script renamed and rewritten; a
    key account whose active script includes the legacy script) and a clean control, each
    through JMAP and ManageSieve only; then sealed."""
    root = run.work / "negative" / "state"
    root.mkdir(mode=0o700)
    server = fresh_store.FreshServer(run.args.old_binary, root)
    server.redactor = run.redactor
    run.redactor.credentials(*server.admin)
    run.servers.append(server)
    users, record = {}, {}
    try:
        server.bootstrap()
        ports = vacation_infrastructure(server, run.sink.port)
        server.restart()
        record["ports"] = {"http": server.http_port, "imap": server.imap_port,
                           "smtp": server.smtp_port}
        mail = Mail(server, users, record, run.evidence)
        mail.step = "negative seed"
        accounts = vacation_accounts(server, users, NEGATIVE_DOMAIN, NEGATIVE_ACCOUNTS)
        record["vacation"] = {"domain": NEGATIVE_DOMAIN, "ports": ports, "accounts": accounts}
        settings = {}
        for label, (_, enabled) in NEGATIVE_ACCOUNTS.items():
            if enabled is None:
                continue
            settings[label] = new_settings(run, label, enabled, html=False)
            set_vacation(mail, label, settings[label])
        boxes = {}
        for label, (name, mailbox, word) in RESERVED_FILING.items():
            boxes[label] = create_mailbox(mail, label, mailbox)
            put_scripts(ports["managesieve"], users[label], label, [
                (name, FILING_SCRIPT.format(word=word, mailbox=mailbox)),
                ("main", INCLUDE_SCRIPT.format(name="managed"))], active="main")
        put_scripts(ports["managesieve"], users["n-edited"], "n-edited", [
            (EDITED_NAME, 'require ["vacation"];\r\nvacation :days 1 "Edited reply.";\r\n')],
            rename=("vacation", EDITED_NAME))
        put_scripts(ports["managesieve"], users["n-key-included"], "n-key-included", [
            ("main", INCLUDE_SCRIPT.format(name="vacation"))], active="main")
        included = {}
        for label, (_, _, word) in RESERVED_FILING.items():
            deliver(run, server, ports["lmtp"], users, label, OTHER_SENDER, f"Negative {word}")
            included[label] = mailbox_total(mail, label, boxes[label])
            expect(included[label] == 1,
                   f"{label}: the writer did not file through the user script `managed`")
        views = {label: vacation_view(mail, label) for label in NEGATIVE_ACCOUNTS}
        scripts = {label: sieve_view(server, mail, label, not NEGATIVE_ACCOUNTS[label][0])
                   for label in NEGATIVE_ACCOUNTS}
        run.quiesce(server)
        server.stop_clean()
    finally:
        server.close()
        run.servers.remove(server)
    shutil.move(str(root / "server.log"), str(run.work / "server-logs" / "writer-negative.log"))
    digest = tree_digest(root)
    seal(root)
    check_sealed(root)
    record["vacation"].update(scripts=scripts, included=included, mailboxes=boxes)
    run.negative = {"root": root, "record": record, "users": users, "admin": server.admin,
                    "sealed": digest, "settings": views, "scripts": scripts,
                    "mailboxes": boxes}
    run.record["negative"] = {"digest": digest, "accounts": accounts, "scripts": scripts,
                              "included": included,
                              "settings": {label: view_digest(view)
                                           for label, view in views.items()}}
    run.log(f"negative seed sealed: tree sha256 {digest}; the includes of the user scripts "
            "named `managed` filed their messages under the writer")


def conversion_on_copy(lane, source, mode, label, record=None, admin=None):
    """A `check` start on a disposable copy of `source`: its exit status, summary, receipts
    and run time. A clean run that ends in SIGABRT is rerun once (Known limits)."""
    run = lane.run
    root = copy_stopped(source, copy_root(run, label))
    server = LaneServer(run.args.candidate_binary, root, record or lane.record,
                        admin or run.admin, run.redactor, run.work / "server-logs", label)
    run.servers.append(server)
    try:
        for attempt in (1, 2):
            started = time.monotonic()
            status, output = server.preflight({CONVERT: mode})
            elapsed = time.monotonic() - started
            summary, conflicts = upgrade_vacation.parse_conversion(output, mode)
            lane.log(f"{label}: {mode} exit {status}, {summary}"
                     + "".join(f"; account {account} script {script} {kind}"
                               for account, script, kind in conflicts))
            if not (status == -signal.SIGABRT and not conflicts and attempt == 1):
                return status, summary, conflicts, elapsed
    finally:
        server.close()
        run.servers.remove(server)
        shutil.rmtree(root, ignore_errors=True)


def interrupted_apply(lane, source, calibration, candidates, roots):
    """Kill `apply` starts on copies of `source`: first at delays bisected around the scan's
    run time, then at random delays across the last bracket, until one stops between two
    accounts' transactions or `PROBES` ran. Each probe's remaining candidates are counted
    by a `check` on a copy of it. Returns the root to resume (the partial one, else the last
    probe killed before any conversion, else the last), how many candidates it left and the
    probes."""
    run = lane.run
    low, high = 0.3 * calibration, 2.0 * calibration
    probes, keep = [], {}
    for number in range(1, PROBES + 1):
        if number <= BISECTIONS:
            delay = (low + high) / 2
        else:
            delay = random.uniform(max(0.0, low - 0.002), high + 0.002)
        label = f"{lane.name}-probe{number}"
        root = copy_stopped(source, copy_root(run, label))
        roots.append(root)
        server = LaneServer(run.args.candidate_binary, root, lane.record, run.admin,
                            run.redactor, run.work / "server-logs", label)
        run.servers.append(server)
        try:
            start, ran = server.interrupt({CONVERT: "apply"}, delay)
        finally:
            server.close()
            run.servers.remove(server)
        printed = VACATION_SUMMARY.search(Path(start["log"]).read_text(errors="replace"))
        status, summary, conflicts, _ = conversion_on_copy(lane, root, "check",
                                                           f"{label}-check")
        expect(not conflicts and status == 0,
               f"{label}: the interrupted conversion left a conflict or a failing check")
        remaining = summary["candidates"]
        outcome = ("partial" if 0 < remaining < candidates
                   else "before" if remaining == candidates else "complete")
        expect(not (printed and remaining),
               f"{label}: the summary was printed but candidates remain")
        probes.append({"probe": number, "delay_us": round(delay * 1e6),
                       "ran_ms": round(ran * 1000, 1), "status": start.get("status"),
                       "summary_printed": bool(printed), "remaining": remaining,
                       "outcome": outcome})
        lane.log(f"{label}: apply killed after {round(ran * 1000, 1)} ms (pid "
                 f"{start['pid']}): {outcome}, {remaining} of {candidates} candidates remain"
                 + (", the summary was printed first" if printed else ""))
        keep[outcome] = (root, remaining)
        if outcome == "partial":
            break
        if number <= BISECTIONS:
            if outcome == "before":
                low = delay
            else:
                high = delay
    chosen = keep.get("partial") or keep.get("before") or keep.get("complete")
    return chosen[0], chosen[1], probes


def mail_rules(mail, label):
    """The account's managed mail rules (x:MailRule/get as the user)."""
    ((name, result),) = mail.calls(label, [("x:MailRule/get", {
        "accountId": registry_account_of(mail, label), "ids": None})], JMAP_REGISTRY)
    expect(name == "x:MailRule/get" and isinstance(result.get("list"), list),
           f"{label}: x:MailRule/get answered {name} {result.get('type')}")
    return sorted(result["list"], key=lambda rule: rule.get("id", ""))


def registry_account_of(mail, label):
    status, body = http(mail.server.url + "/jmap/session", auth=mail.users[label])
    expect(status == 200, f"JMAP session for {label} answered HTTP {status}")
    return runner.response_string(json.loads(body).get("primaryAccounts", {}),
                                  "urn:stalwart:jmap", "JMAP session")


def add_managed_rule(mail, label, mailbox):
    """A managed filing rule set through the registry before the conversion."""
    rule = {"name": "vacation-fixture-file", "isEnabled": True, "position": 0,
            "conditions": {"matchAll": {"0": {"@type": "Subject", "operator": "contains",
                                              "values": {FILING[label][1]: True}}}},
            "actions": {"moveTo": {mailbox: True}, "stopProcessing": True}}
    ((name, result),) = mail.calls(label, [("x:MailRule/set", {
        "accountId": registry_account_of(mail, label), "create": {"rule": rule}})],
        JMAP_REGISTRY)
    expect(name == "x:MailRule/set" and "rule" in (result.get("created") or {}),
           f"{label}: x:MailRule/set answered {name} {result.get('type')}")


def expect_selection(lane, before, after):
    """The conversion's selections (CHANGELOG-fork.md, vacation step 3; the design's
    delayed-conversion checks): the legacy script is gone from every converted account; an
    enabled responder makes document 0 active; a disabled one is imported into an inactive
    document 0 unless document 0 was already active, and the active pointer is kept; every
    user script keeps its id, name, state and source.
    """
    for label in VACATION_ACCOUNTS:
        old, new = before[label], after[label]
        legacy = [script for script in old if script[1] == "vacation"]
        users = [script for script in old if script[1] != "vacation" and script[0] != 0]
        managed = [script for script in new if script[0] == 0]
        rest = [script for script in new if script[0] != 0]
        expect(rest == users, f"{lane.name}: {label}'s user scripts changed")
        expect(not any(script[0] == legacy[0][0] for script in new),
               f"{lane.name}: {label}'s legacy script survived its conversion")
        expect(len(managed) == 1, f"{lane.name}: {label} holds no managed script")
        was_active = any(script[2] for script in old if script[0] == 0)
        should = VACATION_ACCOUNTS[label][1] or was_active
        expect(managed[0][2] == should, f"{lane.name}: {label}'s managed script is "
               f"{'active' if managed[0][2] else 'inactive'}")
        old_active = [script[0] for script in old if script[2]]
        new_active = [script[0] for script in new if script[2]]
        if not VACATION_ACCOUNTS[label][1]:
            expect(old_active == new_active,
                   f"{lane.name}: {label}'s active script changed at the conversion")
    lane.log(f"{lane.name}: selections as the changelog states: the enabled responders' "
             "managed scripts are active, the disabled ones' inactive with the active "
             "script kept, user scripts unchanged in id, name, state and source")


def lane_vacation(lane):
    """Copy C: the delayed conversion on a copy of the main seed."""
    run, vac = lane.run, lane.record["vacation"]
    port = vac["ports"]["lmtp"]
    mailboxes = run.vacation["mailboxes"]
    roots = []
    try:
        # A 1.2.3 start without the conversion flag that serves mail: the legacy responders
        # keep answering, and the changelog says each is recompiled on first use. The start
        # carries the role update (Cutover step 4), without which the user's managed rule
        # below is forbidden.
        lane.start(STALWART_UPDATE_ROLE_PERMISSIONS="true")
        rows = reply_round(run, lane.server, port, run.users, phase_plan("recompile"),
                           "recompile", ENABLED)
        # A recompile is not visible through the protocols. Every delivery reads the script's
        # archive from the store and the reply memory is keyed by the archive's hash (Task 7's
        # record), so a responder rewritten at its first delivery answers the already-answered
        # sender at its second; no such reply means its program loaded unchanged. Observed,
        # not asserted: the allowance holds either way.
        recompiled = sorted(row["responder"] for row in rows
                            if row["sender"] == "answered" and row["replies"])
        lane.record.setdefault("observations", {})[
            f"{lane.name} legacy responders rewritten before the conversion"] = recompiled
        lane.log(f"{lane.name}: responders whose answered sender was answered again before "
                 f"the conversion (a rewrite at the first delivery): {recompiled or 'none'}")
        add_managed_rule(lane.mail, "v-rules", mailboxes["v-rules"])
        totals = filing_round(run, lane.server, port, run.users, lane.mail, mailboxes,
                              "recompile", tuple(FILING))
        expect(totals == {"v-off": 2, "v-rules": 1},
               f"{lane.name}: filing before the conversion gave {totals}")
        rules = {label: mail_rules(lane.mail, label) for label in VACATION_ACCOUNTS}
        expect(len(rules["v-rules"]) == 1 and not any(
            rules[label] for label in VACATION_ACCOUNTS if label != "v-rules"),
            f"{lane.name}: the managed rules before the conversion are not v-rules' one")
        before = {label: sieve_view(lane.server, lane.mail, label,
                                    not VACATION_ACCOUNTS[label][0])
                  for label in VACATION_ACCOUNTS}
        for label in VACATION_ACCOUNTS:
            if label != "v-rules":
                expect(before[label] == run.vacation["scripts"][label],
                       f"{lane.name}: {label}'s scripts changed before the conversion")
        lane.stop()
        source = lane.server.directory
        status, summary, conflicts, elapsed = conversion_on_copy(
            lane, source, "check", f"{lane.name}-check")
        expect(status == 0 and not conflicts
               and summary["candidates"] == len(LEGACY) + len(VACATION_BULK)
               and summary["converted"] == 0,
               f"{lane.name}: the check after the unflagged serving start reported {summary}, "
               f"exit {status}")
        lane.log(f"{lane.name}: every legacy responder is still a clean candidate after the "
                 "unflagged start served mail to it")
        root, remaining, probes = interrupted_apply(lane, source, elapsed,
                                                    len(LEGACY) + len(VACATION_BULK), roots)
        lane.record.setdefault("observations", {})[f"{lane.name} interrupted apply"] = probes
        partial = any(probe["outcome"] == "partial" for probe in probes)
        lane.log(f"{lane.name}: interrupted apply: partial stop observed: "
                 f"{'yes' if partial else 'no'} ({len(probes)} probes); resume from "
                 + ("a partial stop is shown" if partial else
                    "a partial stop is not shown by this run (Task 7's transaction tests cover "
                    "the pre-commit race)"))
        resumed = LaneServer(run.args.candidate_binary, root, lane.record, run.admin,
                             run.redactor, run.work / "server-logs", f"{lane.name}-resumed")
        run.servers.append(resumed)
        candidate = lane.use(resumed)
        try:
            start = lane.start(**{CONVERT: "apply"})
            expect(start["vacation"]["candidates"] == remaining,
                   f"{lane.name}: the resumed apply found {start['vacation']['candidates']} "
                   f"candidates where the interrupted one left {remaining}")
            lane.stop()
            start = lane.start(**{CONVERT: "apply"})
            expect(start["vacation"]["candidates"] == 0 and start["vacation"]["converted"] == 0,
                   f"{lane.name}: the rerun after success reported {start['vacation']}")
            lane.log(f"{lane.name}: the resumed apply converted the {remaining} remaining "
                     "accounts; the rerun after success found nothing to convert")
            views = {label: vacation_view(lane.mail, label) for label in LEGACY}
            upgrade_vacation.legacy_fields_verdict(run.vacation["settings"], views)
            lane.log(f"{lane.name}: every converted responder's isEnabled and five settings "
                     "read back as the writer recorded them")
            after = {label: sieve_view(lane.server, lane.mail, label,
                                       not VACATION_ACCOUNTS[label][0])
                     for label in VACATION_ACCOUNTS}
            expect_selection(lane, before, after)
            rules_after = {label: mail_rules(lane.mail, label) for label in VACATION_ACCOUNTS}
            expect(rules_after == rules,
                   f"{lane.name}: the managed rules changed at the conversion")
            lane.log(f"{lane.name}: v-rules' managed rule is unchanged; no other account "
                     "gained a rule")
            rows += reply_round(run, lane.server, port, run.users, phase_plan("converted"),
                                "converted", ENABLED)
            totals = filing_round(run, lane.server, port, run.users, lane.mail, mailboxes,
                                  "converted", tuple(FILING))
            expect(totals == {"v-off": 3, "v-rules": 2},
                   f"{lane.name}: filing after the conversion gave {totals}")
            lane.log(f"{lane.name}: the include still files v-off's message and v-rules' "
                     "managed rule still files its own")
            upgrade_vacation.suppression_verdict(rows)
            lane.record.setdefault("observations", {})[f"{lane.name} replies"] = (
                run.vacation["writer_rows"] + rows)
            lane.log(f"{lane.name}: replies within the changelog's allowance: "
                     + "; ".join(f"{row['phase']} {row['responder']} {row['sender']} "
                                 f"{row['replies']}/{row['deliveries']}" for row in rows))
            lane.stop()
        finally:
            resumed.close()
            run.servers.remove(resumed)
            lane.use(candidate)
    finally:
        for root in roots:
            shutil.rmtree(root, ignore_errors=True)
    lane.log(f"{lane.name}: the edit racing the conversion is covered by Task 7's "
             "deterministic transaction tests (upgrade_legacy_vacation_conversion), not "
             "reproduced on the binaries")


def lane_negative(lane):
    """The negative seed: `check` and `apply` refuse the whole store; after the writer's
    remedies a new copy checks clean and `apply` converts."""
    run, negative = lane.run, lane.run.negative
    expect(negative is not None and negative.get("sealed"), "the negative seed is missing")
    record, users = negative["record"], negative["users"]
    accounts = record["vacation"]["accounts"]
    expected = {accounts[label]["number"]: kind for label, kind in NEGATIVE_CONFLICTS.items()}
    logs = run.work / "server-logs"
    refused = copy_root(run, f"{lane.name}-refused")
    fixed = copy_root(run, f"{lane.name}-fixed")
    try:
        copy_lane(negative["root"], negative["root"], refused, negative["sealed"])
        server = LaneServer(run.args.candidate_binary, refused, record, negative["admin"],
                            run.redactor, logs, f"{lane.name}-refused")
        run.servers.append(server)
        try:
            outcomes = {}
            for mode in ("check", "apply"):
                status, output = server.preflight({CONVERT: mode}, timeout=180)
                summary, conflicts = upgrade_vacation.parse_conversion(output, mode)
                expect(status != 0, f"{lane.name}: the {mode} of the negative seed exited 0")
                outcomes[mode] = (summary, conflicts)
                lane.log(f"{lane.name}: {mode} exit {status}, {summary}"
                         + "".join(f"; account {account} script {script} {kind}"
                                   for account, script, kind in conflicts))
            run.step(f"{lane.name}: start the candidate without the flag for the readback",
                     server.start)
            mail = Mail(server, users, record, run.evidence)
            mail.step = lane.name
            after = {label: sieve_view(server, mail, label, not NEGATIVE_ACCOUNTS[label][0])
                     for label in NEGATIVE_ACCOUNTS}
            server.stop_clean()
        finally:
            server.close()
            run.servers.remove(server)
        for mode, (summary, conflicts) in outcomes.items():
            upgrade_vacation.negative_verdict(summary, conflicts, expected,
                                              negative["scripts"], after)
        lane.log(f"{lane.name}: check and apply each reported exactly the "
                 f"{len(NEGATIVE_CONFLICTS)} seeded conflicts, converted nothing, and every "
                 "account (the clean control included) reads back its writer scripts")
        # The remedies, under the writer on a new copy (CHANGELOG-fork.md, vacation step 2).
        copy_lane(negative["root"], negative["root"], fixed, negative["sealed"])
        writer = LaneServer(run.args.old_binary, fixed, record, negative["admin"],
                            run.redactor, logs, f"{lane.name}-writer", role="writer")
        run.servers.append(writer)
        try:
            run.step(f"{lane.name}: start the writer for the remedies", writer.start)
            mail = Mail(writer, users, record, run.evidence)
            mail.step = lane.name
            port = record["vacation"]["ports"]["managesieve"]
            # `reserved_name`: copy the user script, re-point the include, verify, delete the
            # old script last, so the filing rule runs at every moment (CHANGELOG-fork.md,
            # "Resolving `reserved_name` while filing keeps working").
            for label in RESERVED_FILING:
                rename_reserved(run, writer, mail, users, label)
            put_scripts(port, users["n-key-included"], "n-key-included",
                        [("main", "keep;\r\n")])
            edited = [script for script in negative["scripts"]["n-edited"]
                      if script[1] == EDITED_NAME]
            expect(len(edited) == 1, f"{lane.name}: n-edited holds no edited script")
            ((name, result),) = mail.calls("n-edited", [("SieveScript/set", {
                "accountId": mail.account_of("n-edited"),
                "destroy": [encode_script_id(mail, "n-edited", edited[0][0])]})],
                JMAP_VACATION)
            expect(name == "SieveScript/set" and len(result.get("destroyed") or []) == 1,
                   f"{lane.name}: SieveScript/set destroy answered {name} "
                   f"{result.get('type')} {result.get('notDestroyed')}")
            writer.stop_clean()
        finally:
            writer.close()
            run.servers.remove(writer)
        lane.log(f"{lane.name}: remedies under the writer: the user scripts named `managed` "
                 f"copied to `{RESERVED_REMEDY}`, their includes re-pointed, verified (no "
                 "script includes `managed`, a delivered message filed through the copy) and "
                 "the old scripts deleted last (ManageSieve), the include of the legacy script "
                 "removed (ManageSieve), the renamed and edited legacy script destroyed "
                 "(SieveScript/set destroy)")
        status, summary, conflicts, _ = conversion_on_copy(
            lane, fixed, "check", f"{lane.name}-recheck", record, negative["admin"])
        expect(status == 0 and not conflicts and summary["candidates"] == 3,
               f"{lane.name}: the check after the remedies reported {summary}, exit {status}")
        candidate = LaneServer(run.args.candidate_binary, fixed, record, negative["admin"],
                               run.redactor, logs, f"{lane.name}-apply")
        run.servers.append(candidate)
        try:
            start = run.step(f"{lane.name}: start the candidate with apply", candidate.start,
                             False, {CONVERT: "apply"})
            summary, conflicts = upgrade_vacation.parse_conversion(
                candidate.start_output(start), "apply")
            expect(not conflicts and summary["converted"] == summary["candidates"] == 3,
                   f"{lane.name}: the apply after the remedies reported {summary}")
            mail = Mail(candidate, users, record, run.evidence)
            mail.step = lane.name
            converted = [label for label, (_, enabled) in NEGATIVE_ACCOUNTS.items()
                         if label != "n-edited" and enabled is not None]
            views = {label: vacation_view(mail, label) for label in converted}
            upgrade_vacation.legacy_fields_verdict(
                {label: negative["settings"][label] for label in converted}, views)
            # The renamed filing rules still file a delivered message after the upgrade.
            for label, (_, mailbox, word) in RESERVED_FILING.items():
                box = negative["mailboxes"][label]
                before = mailbox_total(mail, label, box)
                deliver(run, candidate, record["vacation"]["ports"]["lmtp"], users, label,
                        OTHER_SENDER, f"Negative remedied {word}")
                after = mailbox_total(mail, label, box)
                expect(after == before + 1,
                       f"{lane.name}: {label}'s renamed filing rule did not file a message "
                       f"after the upgrade ({before} then {after} in {mailbox})")
            candidate.stop_clean()
        finally:
            candidate.close()
            run.servers.remove(candidate)
        lane.log(f"{lane.name}: after the remedies the new copy checks clean, apply converts "
                 "the three remaining responders with their settings, and the renamed filing "
                 "rules of " + ", ".join(RESERVED_FILING) + " each file a delivered message")
    finally:
        for root in (refused, fixed):
            shutil.rmtree(root, ignore_errors=True)


def encode_script_id(mail, label, document):
    """The JMAP id of a script document, as SieveScript/get lists it."""
    ((name, result),) = mail.calls(label, [("SieveScript/get", {
        "accountId": mail.account_of(label), "ids": None, "properties": ["id"]})],
        JMAP_VACATION)
    expect(name == "SieveScript/get", f"{label}: SieveScript/get answered {name}")
    for script in result.get("list") or []:
        if decode_id(script["id"]) == document:
            return script["id"]
    raise GateError(f"{label}: script {document} is not listed")


def lane_rollback(lane):
    """Copy D: a candidate-only change after the production order on a rehearsal copy, then
    the untouched seed restored with the old binary and its configuration."""
    run = lane.run
    vacation_check_copy(lane)
    lane.start(**{CONVERT: "apply", "STALWART_UPDATE_ROLE_PERMISSIONS": "true"})
    grant_masked_permissions(lane)
    reindex(lane, (O1, *KEY_ACCOUNTS, *PRODUCTION_ACCOUNTS))
    marker = new_marker("rollback")
    run.redactor.secret(marker)
    imap_append(lane.server, run.users[O1], plain_message(
        f"control@{DOMAIN}", run.users[O1][0], f"Rollback change {marker}",
        "A candidate-only message."), f"{lane.name}: the candidate-only message")
    deadline = time.monotonic() + 180
    while True:
        found = lane.mail.query("admin", O1, {"subject": marker})
        if found is not None and len(found[0]) == 1:
            break
        expect(time.monotonic() < deadline,
               f"{lane.name}: the candidate-only message was not found")
        time.sleep(1)
    changed = dict(run.vacation["settings"]["v-on"], subject=f"Candidate change {marker}")
    set_vacation(lane.mail, "v-on", changed)
    seen = vacation_view(lane.mail, "v-on")["subject"] == changed["subject"]
    rehearsal = {"change": {"mail": found[0][0], "vacation": "v-on"},
                 "seen": {"mail": True, "vacation": seen}}
    lane.log(f"{lane.name}: candidate-only changes made and read back on the rehearsal copy: "
             f"a message in O1 ({found[0][0]}) and v-on's vacation subject")
    lane.stop()
    restore = copy_root(run, f"{lane.name}-restore")
    try:
        copy_lane(run.seed_root, run.seed_root, restore, run.sealed)
        lane.log(f"{lane.name}: restored the untouched seed (tree sha256 {run.sealed}) with "
                 "its configuration")
        writer = LaneServer(run.args.old_binary, restore, lane.record, run.admin,
                            run.redactor, run.work / "server-logs", f"{lane.name}-restore",
                            role="writer")
        run.servers.append(writer)
        candidate = lane.use(writer)
        run.lane_roles = None
        try:
            lane.start()
            restored = writer_view(run, writer, lane.mail)
            ((name, result),) = lane.mail.calls("admin", [("Email/query", {
                "accountId": lane.mail.account_of(O1), "filter": {"subject": marker}})])
            expect(name == "Email/query" and not result.get("ids"),
                   f"{lane.name}: the restore finds the candidate-only message")
            upgrade_vacation.rollback_verdict(run.vacation["rollback"], rehearsal, restored)
            lane.stop()
        finally:
            writer.close()
            run.servers.remove(writer)
            lane.use(candidate)
    finally:
        shutil.rmtree(restore, ignore_errors=True)
    lane.log(f"{lane.name}: the old binary on the restored seed: every old login, O1's and "
             "the ordinary account's mail ids, the key accounts' served ids, the shared "
             "event's content, the responders' settings and every vacation account's scripts "
             "read back as recorded; the candidate-only changes are absent")


def lane_remedy(lane):
    """Task 6's rollback remedy, labelled as the remedy, not a rollback: the candidate
    rebuilds K1 (version 2), then the old binary on the same copy refuses K1's keyed read,
    runs K1's reindex task, and serves the next keyed request (version 1 again)."""
    run = lane.run
    lane.start()
    keyed_rebuild(lane, K1)
    lane.stop()
    expect_rebuilt(lane, lane.inspect(), K1)
    lane.log(f"{lane.name}: offline: K1 holds a version 2 manifest")
    writer = LaneServer(run.args.old_binary, lane.server.directory, lane.record, run.admin,
                        run.redactor, run.work / "server-logs", f"{lane.name}-writer",
                        role="writer")
    run.servers.append(writer)
    candidate = lane.use(writer)
    try:
        lane.start()
        ((name, result),) = lane.mail.calls(K1, [("Email/get", {
            "accountId": lane.mail.account_of(K1), "ids": [lane.record["keys"][K1]["needle"]],
            "properties": ["id"]})])
        expect(name == "error" and (result.get("type") == "serverUnavailable"
                                    or is_unavailable(result)),
               f"{lane.name}: K1's keyed Email/get under the old binary answered {name} "
               f"{result.get('type')}")
        lane.log(f"{lane.name}: the old binary refuses K1's keyed Email/get "
                 f"({result.get('type')})")
        reindex(lane, (K1,))
        (ids, _), unavailable = lane.mail.served(K1, K1, FULL, lane.args.rebuild_bound,
                                                 f"{lane.name}: K1")
        expect(ids == [lane.record["keys"][K1]["needle"]],
               f"{lane.name}: K1's served query returned {ids}")
        lane.log(f"{lane.name}: after the reindex under the old binary K1's keyed query is "
                 f"served after {unavailable} unavailable answers")
        lane.stop()
        inspection = lane.inspect()
        expect(inspection["field152"].get(lane.number(K1)) == 1,
               f"{lane.name}: K1's field 152 is not a version 1 manifest after the remedy")
        lane.log(f"{lane.name}: offline: K1 holds a version 1 manifest again")
    finally:
        writer.close()
        run.servers.remove(writer)
        lane.use(candidate)


LANES.update({"vacation": lane_vacation, NEGATIVE_LANE: lane_negative,
              "rollback": lane_rollback, "remedy": lane_remedy})


def lane_list(text):
    lanes = [lane.strip() for lane in text.split(",") if lane.strip()]
    if not lanes or len(set(lanes)) != len(lanes) or any(lane not in LANES for lane in lanes):
        raise argparse.ArgumentTypeError(f"lanes are a comma list of {', '.join(LANES)}")
    return lanes


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--old-binary", required=True, type=Path)
    parser.add_argument("--candidate-binary", required=True, type=Path)
    parser.add_argument("--passkey-client", required=True, type=Path)
    parser.add_argument("--inspector", required=True, type=Path,
                        help="The upgrade-store-inspector executable (tests/store-inspector)")
    parser.add_argument("--log-dir", required=True, type=Path,
                        help="New private directory for the sanitized logs and evidence")
    parser.add_argument("--work-dir", type=Path,
                        help="New directory for the seed and the lanes (default: a temporary "
                             "one); store images are removed at the end either way")
    parser.add_argument("--lanes", type=lane_list, default=list(LANES))
    parser.add_argument("--hold", type=int, default=60,
                        help="Hold window D: seconds between a reindex task's creation and due")
    parser.add_argument("--page-size", type=int, default=2,
                        help="P: the index queue query's page size")
    parser.add_argument("--task-bound", type=int, default=1800)
    parser.add_argument("--drain-bound", type=int, default=1800)
    parser.add_argument("--drain-rounds", type=int, default=600)
    parser.add_argument("--rebuild-bound", type=int, default=300)
    parser.add_argument("--old-sha256")
    parser.add_argument("--candidate-sha256")
    parser.add_argument("--candidate-source")
    parser.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT)
    args = parser.parse_args(argv)
    for name in ("hold", "page_size", "task_bound", "drain_bound", "drain_rounds",
                 "rebuild_bound", "timeout"):
        if getattr(args, name) <= 0:
            parser.error(f"--{name.replace('_', '-')} must be positive")
    try:
        return Run(args).run()
    except (OSError, ValueError) as error:
        print(f"{PREFIX}FAILED: {type(error).__name__}: the log directory", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
