# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""The legacy vacation, rollback and remedy checks of the 1.2.3 upgrade (Task 11 part C).

`upgrade_store.py`'s vacation seed and its `vacation`, `negative`, `rollback` and `remedy`
lanes use these helpers: a loopback SMTP sink that receives the vacation replies the servers
relay to the test senders' remote domain, LMTP delivery of inbound test mail, a ManageSieve
client for user scripts, and the pure checks of the conversion's output, the reply allowance,
the legacy fields, the refused negative store and the rollback restore.

Expected outcomes come from `CHANGELOG-fork.md` (vacation steps 1 to 4, the remedy table, the
suppression paragraph, Rollback), the upgrade outcome note's Task 7 record and the plan's
Copy C and Copy D; never from what the candidate does. The sink keeps each reply's envelope
recipients and the label of the responder whose subject marker it carries, never a body; the
module's messages carry labels, counts, ids and fixed kinds only.

Standard library and the product harnesses only (`fresh_store`, `upgrade_matrix`'s line
connection); it never
imports `upgrade_store`, which runs as `__main__`.
"""

from __future__ import annotations

import base64
import email.parser
import re
import smtplib
import socketserver
import threading
import uuid

from fresh_store import GateError, expect
from upgrade_matrix import LineConn

# The thirteen fixed conflict kinds (crates/email/src/sieve/legacy_vacation.rs, as_str).
CONFLICT_KINDS = ("multiple_legacy", "repurposed", "missing_source", "source_mismatch",
                  "unrepresentable", "unreadable_destination", "existing_managed_vacation",
                  "dormant_rules", "included_legacy", "included_managed", "unsafe_include",
                  "uncompilable_script", "reserved_name")
SUMMARY = re.compile(r"legacy vacation (?P<mode>check|apply): accounts (?P<accounts>\d+) "
                     r"candidates (?P<candidates>\d+) converted (?P<converted>\d+) "
                     r"conflicts (?P<conflicts>\d+)")
CONFLICT = re.compile(r"legacy vacation conflict: account (\d+) script (\d+) kind ([a-z_]+)")
FIELDS = ("isEnabled", "fromDate", "toDate", "subject", "textBody", "htmlBody")


# The conversion's operator output.

def parse_conversion(text, mode):
    """The summary of `mode` and its conflict receipts, (account, script, kind) each.

    Every line that starts with "legacy vacation " is the summary or a receipt and nothing
    else; a receipt embedded in another line (a trace that quoted it) fails too, as does a
    count that differs from the receipts printed.
    """
    summaries, conflicts = [], []
    for line in text.splitlines():
        if not line.startswith("legacy vacation "):
            expect("legacy vacation conflict" not in line,
                   "a conflict receipt appears inside another output line")
            continue
        if match := SUMMARY.fullmatch(line):
            summaries.append(match)
        elif match := CONFLICT.fullmatch(line):
            expect(match[3] in CONFLICT_KINDS,
                   "a conflict receipt names a kind outside the thirteen fixed kinds")
            conflicts.append((int(match[1]), int(match[2]), match[3]))
        else:
            raise GateError("a conversion line carries more than counts, account and script "
                            "ids and a fixed kind")
    expect(len(summaries) == 1 and summaries[0]["mode"] == mode,
           f"the output holds {len(summaries)} conversion summaries where one {mode} summary "
           "was required")
    summary = {key: int(value) for key, value in summaries[0].groupdict().items()
               if key != "mode"}
    expect(summary["conflicts"] == len(conflicts),
           f"the summary counts {summary['conflicts']} conflicts but {len(conflicts)} receipts "
           "were printed")
    return summary, conflicts


# Reply allowance.

# (phase, sender kind) -> inclusive (fewest, most) replies over the phase's deliveries.
# writer: the released responder answers once and suppresses the repeat; recompile: a 1.2.3
# start that serves mail before the conversion keeps answering through the legacy script and
# recompiles it on first use, one more reply per rewrite at most, a fresh sender exactly one
# (Task 7's suppression test: the delivery that recompiles answers a fresh sender);
# converted: the conversion's rewrite allows an answered sender one more, a fresh sender
# exactly one, repeats none (CHANGELOG-fork.md, the vacation paragraph on suppression; Task
# 7's "lazy recompile resets duplicate-reply suppression").
ALLOWANCE = {("writer", "answered"): (1, 1), ("recompile", "answered"): (0, 1),
             ("recompile", "fresh"): (1, 1), ("converted", "answered"): (0, 1),
             ("converted", "fresh"): (1, 1)}


def suppression_verdict(rows):
    """Each row: phase, responder label, enabled, sender kind, deliveries, replies."""
    expect(rows, "no reply observation was made")
    for row in rows:
        label = f"{row['phase']}: {row['responder']} and the {row['sender']} sender"
        if not row["enabled"]:
            expect(row["deliveries"] >= 1, f"{label}: no delivery was made")
            expect(row["replies"] == 0,
                   f"{label}: a disabled responder answered {row['replies']} times")
            continue
        expect(row["deliveries"] >= 2,
               f"{label}: {row['deliveries']} delivery cannot show that a repeat is suppressed")
        key = (row["phase"], row["sender"])
        expect(key in ALLOWANCE, f"{label}: no allowance is defined for this phase and sender")
        fewest, most = ALLOWANCE[key]
        expect(fewest <= row["replies"] <= most,
               f"{label}: {row['replies']} replies over {row['deliveries']} deliveries where "
               f"{fewest} to {most} are allowed")


# Legacy fields.

def legacy_fields_verdict(recorded, observed):
    """The five settings and isEnabled of every recorded responder read back unchanged."""
    expect(recorded, "no legacy setting was recorded")
    for label, settings in recorded.items():
        expect(label in observed, f"{label}: no vacation response was read back")
        after = observed[label]
        for field in FIELDS:
            expect(field in settings and field in after and settings[field] == after[field],
                   f"{label}: the vacation response's {field} did not survive")


# The negative seed.

def negative_verdict(summary, conflicts, expected, before, after):
    """A refused store: no conversion, exactly the expected (account, kind) receipts, and
    every account, the clean control included, read back unchanged."""
    expect(summary["converted"] == 0,
           f"the refused store converted {summary['converted']} accounts")
    expect(summary["conflicts"] == len(expected) == len(conflicts),
           f"the store reported {summary['conflicts']} conflicts where {len(expected)} were "
           "seeded")
    found = {(account, kind) for account, _, kind in conflicts}
    expect(found == set(expected.items()),
           "the conflicts reported differ from the seeded ones: "
           + ", ".join(f"account {account} {kind}" for account, kind in sorted(found)))
    expect(set(before) == set(after), "the accounts read back differ from those recorded")
    for label in sorted(before):
        expect(before[label] == after[label],
               f"{label}: the refused store changed the account's Sieve state")


# Rollback.

ROLLBACK_SECTIONS = ("logins", "mail", "keyed", "calendar", "vacation", "scripts")


def rollback_verdict(expected, rehearsal, restored):
    """The restored snapshot under the old binary: every section read back as the writer
    recorded it, and the candidate-only change, seen on the rehearsal copy, absent."""
    seen = rehearsal.get("seen") or {}
    expect(seen.get("mail") is True and seen.get("vacation") is True,
           "the candidate-only change was not seen on the rehearsal copy, so its absence "
           "proves nothing")
    expect(restored.get("started") is True, "the old binary did not start on the restore")
    for section in ROLLBACK_SECTIONS:
        expect(section in restored, f"the restore's {section} were not read back")
        value = restored[section]
        want = expected[section]
        if section == "logins":
            value, want = sorted(value), sorted(want)
        expect(value == want, f"the restore's {section} differ from the writer's record")
    change = rehearsal["change"]
    for ids in restored["mail"].values():
        expect(change["mail"] not in ids, "the candidate-only message is present on the restore")
    expect(restored["vacation"].get(change["vacation"]) == expected["vacation"][
        change["vacation"]], "the candidate-only vacation change is present on the restore")


# The outbound sink.

class Sink(socketserver.ThreadingTCPServer):
    """A loopback SMTP sink: it accepts every message and keeps, per message, the envelope
    recipients and the label `classify` gives its Subject (None when no marker matches)."""

    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, port, classify):
        self.classify = classify
        self.lock = threading.Lock()
        self.replies = []
        super().__init__(("127.0.0.1", port), SinkSession)
        self.port = self.server_address[1]
        self.thread = threading.Thread(target=self.serve_forever, name="vacation-sink",
                                       daemon=True)
        self.thread.start()

    def keep(self, recipients, subject):
        label = self.classify(subject)
        with self.lock:
            self.replies.append((tuple(sorted(recipients)), label))

    def snapshot(self):
        with self.lock:
            return list(self.replies)

    def close(self):
        self.shutdown()
        self.server_close()


class SinkSession(socketserver.StreamRequestHandler):
    timeout = 60

    def reply(self, line):
        self.wfile.write(line.encode() + b"\r\n")

    def handle(self):
        self.reply("220 vacation-sink.test")
        recipients = []
        while True:
            line = self.rfile.readline(65536)
            if not line:
                return
            verb = line.split(b" ", 1)[0].strip().upper()
            if verb in (b"EHLO", b"HELO"):
                self.reply("250 vacation-sink.test")
            elif verb == b"MAIL":
                recipients = []
                self.reply("250 2.1.0 OK")
            elif verb == b"RCPT":
                text = line.decode("utf-8", "replace")
                recipients.append(text.split("<", 1)[-1].split(">", 1)[0].lower())
                self.reply("250 2.1.5 OK")
            elif verb == b"DATA":
                self.reply("354 End data with <CR><LF>.<CR><LF>")
                data = self.read_data()
                if data is None:
                    return
                headers = email.parser.BytesHeaderParser().parsebytes(data)
                self.server.keep(recipients, str(headers.get("Subject", "")))
                recipients = []
                self.reply("250 2.0.0 OK")
            elif verb in (b"RSET", b"NOOP"):
                self.reply("250 2.0.0 OK")
            elif verb == b"QUIT":
                self.reply("221 2.0.0 Bye")
                return
            else:
                self.reply("502 5.5.1 Command not implemented")

    def read_data(self):
        lines = []
        while True:
            line = self.rfile.readline(1 << 20)
            if not line:
                return None
            if line in (b".\r\n", b".\n"):
                return b"".join(lines)
            lines.append(line[1:] if line.startswith(b".") else line)


# Inbound mail and user scripts.

def inbound_message(sender, recipient, subject):
    return "\r\n".join([f"From: {sender}", f"To: {recipient}", f"Subject: {subject}",
                        f"Message-ID: <{uuid.uuid4().hex}@vacation-remote.test>",
                        "Date: Sat, 12 Dec 2026 09:00:00 +0000", "MIME-Version: 1.0",
                        "Content-Type: text/plain; charset=utf-8", "",
                        "Synthetic upgrade vacation fixture.", ""]).encode()


def lmtp_deliver(port, sender, recipient, subject):
    """One message to one local recipient over the loopback LMTP listener."""
    try:
        with smtplib.LMTP("127.0.0.1", port, local_hostname="vacation-remote.test",
                          timeout=60) as client:
            refused = client.sendmail(sender, [recipient],
                                      inbound_message(sender, recipient, subject))
    except smtplib.SMTPResponseException as error:
        status = error.smtp_error.split(b" ", 1)[0].decode("ascii", "replace")
        raise GateError(f"LMTP delivery failed: {type(error).__name__} {error.smtp_code} "
                        f"{status}") from None
    except (smtplib.SMTPException, OSError) as error:
        raise GateError(f"LMTP delivery failed: {type(error).__name__}") from None
    expect(not refused, "LMTP refused a vacation fixture recipient")


LITERAL = re.compile(r"\{([0-9]{1,9})\+?\}")
LISTED = re.compile(r'"((?:[^"\\]|\\.)*)"( ACTIVE)?')


def read_literal(conn, what):
    """A `{n}` line and the n bytes after it, from a `LineConn`, as text."""
    head = conn.line()
    match = LITERAL.fullmatch(head) if isinstance(head, str) else None
    expect(match is not None, f"{what} was refused")
    size = int(match.group(1))
    while len(conn.buffer) < size:
        expect(conn.fill(15) is True, f"{what}: the connection ended before the script")
    data, conn.buffer = conn.buffer[:size], conn.buffer[size:]
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        raise GateError(f"{what}: the script is not UTF-8") from None


def script_entry(line, label):
    """One LISTSCRIPTS line: (name, active). Quoted names only (no literal names)."""
    match = LISTED.fullmatch(line)
    expect(match is not None, f"{label}: LISTSCRIPTS answered an unexpected line")
    return re.sub(r"\\(.)", r"\1", match.group(1)), match.group(2) is not None


def includes_name(source, name):
    """Whether a script's `include` command names `name`, in any case (the runbook's step 3:
    no script still includes `managed`). The include's argument is a quoted string; the
    fixture's scripts carry no comments or multi-line strings."""
    return any(argument[1:-1].lower() == name.lower()
               for command in re.findall(r"(?im)^\s*include\b([^;]*);", source)
               for argument in re.findall(r'"(?:[^"\\]|\\.)*"', command))


class SieveSession:
    """A ManageSieve session over implicit TLS, authenticated with PLAIN."""

    def __init__(self, port, login, secret, label):
        self.label = label
        self.conn = LineConn(port)
        self.conn.until(["OK"], label)
        token = base64.b64encode(f"\0{login}\0{secret}".encode()).decode()
        self.command(f'AUTHENTICATE "PLAIN" "{token}"', "the ManageSieve login")

    def command(self, line, what):
        self.conn.send(line + "\r\n")
        answer = self.conn.until(["OK", "NO", "BYE"], self.label)
        expect(answer.startswith("OK"), f"{self.label}: {what} was refused")

    def put(self, name, script):
        data = script.encode()
        self.conn.send(f'PUTSCRIPT "{name}" {{{len(data)}+}}\r\n'.encode() + data + b"\r\n")
        answer = self.conn.until(["OK", "NO", "BYE"], self.label)
        expect(answer.startswith("OK"), f"{self.label}: PUTSCRIPT {name} was refused")

    def rename(self, old, new):
        self.command(f'RENAMESCRIPT "{old}" "{new}"', f"RENAMESCRIPT {old}")

    def activate(self, name):
        self.command(f'SETACTIVE "{name}"', f"SETACTIVE {name}")

    def get(self, name):
        """GETSCRIPT: the script's source (RFC 5804 2.9, a literal and then OK)."""
        self.conn.send(f'GETSCRIPT "{name}"\r\n')
        source = read_literal(self.conn, f"{self.label}: GETSCRIPT {name}")
        answer = self.conn.until(["OK", "NO", "BYE"], self.label)
        expect(answer.startswith("OK"), f"{self.label}: GETSCRIPT {name} was refused")
        return source

    def scripts(self):
        """LISTSCRIPTS: [(name, active)] (RFC 5804 2.7)."""
        self.conn.send("LISTSCRIPTS\r\n")
        listed = []
        while True:
            line = self.conn.line()
            expect(isinstance(line, str),
                   f"{self.label}: the connection ended or went quiet in LISTSCRIPTS")
            if line.startswith(("OK", "NO", "BYE")):
                expect(line.startswith("OK"), f"{self.label}: LISTSCRIPTS was refused")
                return listed
            listed.append(script_entry(line, self.label))

    def delete(self, name):
        self.command(f'DELETESCRIPT "{name}"', f"DELETESCRIPT {name}")

    def close(self):
        try:
            self.conn.send("LOGOUT\r\n")
        finally:
            self.conn.close()
