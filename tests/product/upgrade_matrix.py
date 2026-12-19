# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""The final-product control matrix of the 1.2.3 upgrade (Task 11 part B2).

Run on a running candidate lane by `upgrade_store.py`'s `matrix` lane, with fresh disposable
accounts of its own domain, the updated default roles and real protocol entry points only:
HTTP (JMAP, DAV, the vault and OAuth endpoints), IMAP and IDLE, POP3, ManageSieve, SMTP
submission, WebSocket and EventSource. Each refusal of the design's table sits beside its
ordinary authorized success (the positive control, run first), with the pending and enrolled
outcomes and a readback that shows the refusal left nothing behind.

Expected outcomes come from the design ("Protocol responses and setup precedence", the
refusal table), `CHANGELOG-fork.md` ("Authentication and session changes") and the upgrade
outcome note's Task 2, 4, 5, 8 and 9 records; never from what the candidate does. A case that
needs deliberately inconsistent credentials, a prepared fixture or a forced interleaving is
recorded as such (`evidence`), never as shipping-binary evidence.

The module imports only the standard library and the product harnesses (`fresh_store`,
`runner`, `upgrade_passkey_masked`); it never imports `upgrade_store`, which runs as
`__main__`. Its messages carry labels, statuses and fixed refusal texts, never a response
body, a password, a token or a marker.
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import struct
import time
from urllib.parse import quote, urlencode, urlsplit, parse_qs
import uuid
import xml.etree.ElementTree as ET

import fresh_store
from fresh_store import GateError, expect, tls_context
import runner
import upgrade_passkey_masked as passkeys

DOMAIN = "upgrade-matrix.test"
CORE = "urn:ietf:params:jmap:core"
MAIL = "urn:ietf:params:jmap:mail"
REGISTRY = "urn:stalwart:jmap"
CALENDARS = "urn:ietf:params:jmap:calendars"
PRINCIPALS = "urn:ietf:params:jmap:principals"
AVAILABILITY = "urn:ietf:params:jmap:principals:availability"
MDN = "urn:ietf:params:jmap:mdn"
SUBMISSION = "urn:ietf:params:jmap:submission"
CALDAV = "urn:ietf:params:xml:ns:caldav"
CALENDARSERVER = "http://calendarserver.org/ns/"
DAV = "DAV:"
SHIPPING = "shipping binary"
CREDENTIALS_CONFLICT = "account already has credentials"
MASKED_CONFLICT = "account already holds masked addresses"
HOURS_CONFLICT = "account already holds working hours"
RESOURCE_CONFLICT = "not a user account"
HOURS_REFUSAL = "Working hours are unavailable for zero-access accounts."
TYPE_REFUSAL = "Cannot change the type of an existing account."
ACCESS_CHANGED = "* BYE Account access changed"
# What a stream or a line read waits for before it calls the peer quiet.
QUIET = object()
OAUTH_SCOPE = "urn:ietf:params:oauth:scope:calendars urn:ietf:params:oauth:scope:mail"
OAUTH_CLIENT = "upgrade-matrix-control"
OAUTH_REDIRECT = "https://example.org/upgrade-matrix/"
# The access token's signed lifetime while the Bearer expiry case runs, in milliseconds:
# the registry's minimum (`OidcProvider.accessTokenExpiry`, ten minutes). The sessions are
# probed every KEEPALIVE seconds until shortly before the expiry, so no idle timeout ends
# them first.
SHORT_TOKEN_MS = 600_000
KEEPALIVE = 100
# The SMTP sessions of the expiry case open this long before the expiry, well inside
# upstream's SMTP session-duration limit, which ends a session with 421 4.3.2.
SMTP_LEAD = 150
SMTP_TOO_LONG = "421 4.3.2"

# Weekdays 08:15 to 16:45 in an explicit zone: the slot times and the zone are both markers
# of a stored schedule. The default record is what a cleared account reads back.
PRIVATE_HOURS = {
    "enable": True, "timeZone": "Europe/Lisbon",
    "slots": {"0": {"days": {"monday": True, "tuesday": True, "wednesday": True,
                             "thursday": True, "friday": True},
                    "start": "08:15", "end": "16:45"}},
}
DEFAULT_HOURS = {"enable": False, "timeZone": None, "slots": {}}
HOURS_MARKERS = ("08:15", "16:45", "Lisbon", "081500", "164500")

# Weekdays 08:15 to 16:45, floating time (Task 4's fixture).
VAVAILABILITY = (
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//upgrade matrix//EN\r\n"
    "BEGIN:VAVAILABILITY\r\nUID:matrix-availability\r\nDTSTAMP:20240101T000000Z\r\n"
    "BUSYTYPE:BUSY-UNAVAILABLE\r\nBEGIN:AVAILABLE\r\nUID:matrix-availability-0\r\n"
    "DTSTAMP:20240101T000000Z\r\nDTSTART:20240101T081500\r\nDTEND:20240101T164500\r\n"
    "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR\r\nEND:AVAILABLE\r\nEND:VAVAILABILITY\r\n"
    "END:VCALENDAR\r\n")
# Every day, all day: upstream maps it to "disable", a no-op on an account without hours.
WHOLE_WEEK = (
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//upgrade matrix//EN\r\n"
    "BEGIN:VAVAILABILITY\r\nUID:matrix-availability\r\nDTSTAMP:20240101T000000Z\r\n"
    "BUSYTYPE:BUSY-UNAVAILABLE\r\nBEGIN:AVAILABLE\r\nUID:matrix-availability-0\r\n"
    "DTSTAMP:20240101T000000Z\r\nDTSTART:20240101T000000\r\nDTEND:20240102T000000\r\n"
    "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR,SA,SU\r\nEND:AVAILABLE\r\nEND:VAVAILABILITY\r\n"
    "END:VCALENDAR\r\n")
INVALID_CALENDAR = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//upgrade matrix//EN\r\nEND:VCALENDAR\r\n"


# The checkers: pure functions over what a protocol answered.

def describe(observed):
    if isinstance(observed, tuple):
        return " ".join(str(part) for part in observed)
    return str(observed)


def shape(transcript):
    """A transcript's shape for a failure message: each line's first word or status, the
    frame and event types, the close and the end; never a line's text."""
    lines = [" ".join(line.split()[:3])[:24] for line in transcript.get("lines") or ()]
    return (f"lines {lines}, frames {transcript.get('frames')}, events "
            f"{transcript.get('events')}, close {transcript.get('close')}, "
            f"eof {transcript.get('eof')}")


def expect_refused(observed, expected, label):
    """A refusal must be answered exactly as the design's table says, never as a success
    or another error."""
    expect(observed == expected,
           f"{label}: expected the refusal {describe(expected)}, observed {describe(observed)}")


def expect_served(observed, expected, label):
    """A positive control: the ordinary authorized request is served."""
    expect(observed == expected,
           f"{label}: the positive control was not served ({describe(expected)} expected, "
           f"{describe(observed)} observed)")


def expect_unchanged(before, after, label):
    """A refusal leaves no side effect: the readback after it equals the one before."""
    expect(before == after, f"{label}: a side effect was observed after the refusal")


def expect_ended(protocol, transcript, label):
    """A session whose credential is gone ends as CHANGELOG-fork.md says: IMAP `* BYE`,
    SMTP `421`, ManageSieve `NO` then the close, POP3 closes, a WebSocket closes with 1008,
    an EventSource stream ends; nothing is served first."""
    eof = transcript.get("eof") is True
    lines = list(transcript.get("lines") or ())
    if protocol == "imap":
        ended = (eof and bool(lines) and lines[0].startswith(ACCESS_CHANGED)
                 and all(line.startswith("* BYE") for line in lines))
    elif protocol == "idle":
        ended = eof and len(lines) == 1 and lines[0].startswith(ACCESS_CHANGED)
    elif protocol == "pop3":
        ended = eof and not lines
    elif protocol == "sieve":
        ended = eof and len(lines) == 1 and lines[0].startswith(("NO", "BYE"))
    elif protocol == "smtp":
        # Upstream's own session-duration end (421 4.3.2) is not a credential end.
        ended = (eof and len(lines) == 1 and lines[0].startswith("421")
                 and not lines[0].startswith(SMTP_TOO_LONG))
    elif protocol == "websocket":
        ended = eof and transcript.get("close") == 1008 and not transcript.get("frames")
    elif protocol == "eventsource":
        ended = eof and not transcript.get("events")
    else:
        raise GateError(f"{label}: unknown protocol {protocol}")
    expect(ended, f"{label}: the {protocol} session survived the credential change "
           f"({shape(transcript)})")


def expect_closed(protocol, transcript, label):
    """An ordinary session ended by upstream: no success answer, then the connection or
    stream closed. Upstream fixes no wording, so only the end is checked."""
    lines = transcript.get("lines") or []
    served = {"imap": lambda line: line.startswith(f"{transcript.get('tag')} OK"),
              "pop3": lambda line: line.startswith("+OK"),
              "sieve": lambda line: line.startswith("OK"),
              "smtp": lambda line: line.startswith("250")}
    if protocol in served:
        ended = transcript.get("eof") and not any(served[protocol](line) for line in lines)
    elif protocol in ("websocket", "eventsource"):
        ended = (transcript.get("eof") and not transcript.get("frames")
                 and not transcript.get("events"))
    else:
        raise GateError(f"{label}: unknown protocol {protocol}")
    expect(ended, f"{label}: the {protocol} session survived the credential change "
           f"({shape(transcript)})")


def expect_kept(protocol, transcript, label, tag=None):
    """A session whose credential is still valid is served."""
    eof = transcript.get("eof") is True
    lines = list(transcript.get("lines") or ())
    if protocol in ("imap", "idle"):
        kept = (not eof and any(line.startswith(f"{tag} OK") for line in lines)
                and not any(line.startswith("* BYE") for line in lines))
    elif protocol == "pop3":
        kept = not eof and bool(lines) and lines[0].startswith("+OK")
    elif protocol == "sieve":
        kept = not eof and bool(lines) and lines[-1].startswith("OK")
    elif protocol == "smtp":
        kept = not eof and bool(lines) and lines[0].startswith("250")
    elif protocol == "websocket":
        kept = (not eof and transcript.get("close") is None
                and bool(transcript.get("frames")))
    elif protocol == "eventsource":
        kept = not eof and bool(transcript.get("events"))
    else:
        raise GateError(f"{label}: unknown protocol {protocol}")
    expect(kept, f"{label}: the {protocol} session was not served ({shape(transcript)})")


def require_helper(path):
    path = Path(path)
    expect(path.is_file() and os.access(path, os.X_OK),
           "the passkey helper is missing or lacks execute permission")
    return path


def helper_controls(server, scratch, failing=None):
    """The passkey helper is required: a missing one is refused before any request, and a
    failing one fails its step."""
    labels = []
    try:
        passkeys.Controls(server, Path(scratch) / "missing-passkey-helper")
    except GateError:
        labels.append("a missing passkey helper is refused before any request")
    else:
        raise GateError("a missing passkey helper was accepted")
    script = Path(scratch) / "failing-passkey-helper"
    script.write_text(failing or "#!/bin/sh\nexit 3\n")
    script.chmod(0o700)
    controls = passkeys.Controls(server, script)
    try:
        controls.helper("new", "credential")
    except GateError:
        labels.append("a failing passkey helper fails its step")
    else:
        raise GateError("a failing passkey helper's step was accepted")
    finally:
        script.unlink()
    return labels


# Line protocols.

def sasl_plain(user, secret):
    return base64.b64encode(f"\0{user}\0{secret}".encode()).decode()


def sasl_bearer(user, token):
    return base64.b64encode(f"n,a={user},\x01auth=Bearer {token}\x01\x01".encode()).decode()


class LineConn:
    """One TCP connection, TLS or not, read line by line."""

    def __init__(self, port, tls=True, timeout=15):
        try:
            raw = socket.create_connection(("127.0.0.1", port), timeout=timeout)
            self.sock = (tls_context().wrap_socket(raw, server_hostname="localhost")
                         if tls else raw)
        except OSError as error:
            raise GateError(f"connection to port {port} failed ({type(error).__name__})") \
                from None
        self.buffer = b""
        self.closed = False

    def send(self, data):
        try:
            self.sock.sendall(data.encode() if isinstance(data, str) else data)
        except OSError:
            self.closed = True

    def fill(self, timeout):
        """More bytes; False at the peer's close; QUIET when nothing came in time."""
        if self.closed:
            return False
        self.sock.settimeout(timeout)
        try:
            chunk = self.sock.recv(65536)
        except (socket.timeout, TimeoutError):
            return QUIET
        except (OSError, ssl.SSLError):
            chunk = b""
        if not chunk:
            self.closed = True
            return False
        self.buffer += chunk
        return True

    def line(self, timeout=15):
        """The next line without its end; None at the peer's close; QUIET on silence."""
        while b"\n" not in self.buffer:
            filled = self.fill(timeout)
            if filled is QUIET:
                return QUIET
            if not filled:
                if self.buffer:
                    rest, self.buffer = self.buffer, b""
                    return rest.decode("utf-8", "replace")
                return None
        line, self.buffer = self.buffer.split(b"\n", 1)
        return line.rstrip(b"\r").decode("utf-8", "replace")

    def until(self, prefixes, label, timeout=15):
        while True:
            line = self.line(timeout)
            expect(line is not None and line is not QUIET,
                   f"{label}: the connection ended or went quiet before {prefixes[0]!r}")
            if line.startswith(tuple(prefixes)):
                return line

    def rest(self, timeout=5):
        """The lines until the peer's close: (lines, closed)."""
        lines = []
        while len(lines) < 20:
            line = self.line(timeout)
            if line is None:
                return lines, True
            if line is QUIET:
                return lines, False
            lines.append(line)
        return lines, False

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


class MailSession:
    """An authenticated IMAP, POP3, ManageSieve or SMTP submission session and its probe:
    one command that renews the session's token first (IMAP NOOP, POP3 STAT, ManageSieve
    LISTSCRIPTS, SMTP MAIL FROM), as Task 5's tests probe it."""

    def __init__(self, protocol, port, login, secret, sender, label, mechanism="PLAIN"):
        self.protocol, self.sender, self.label, self.seq = protocol, sender, label, 0
        self.conn = LineConn(port)
        response = (sasl_plain(login, secret) if mechanism == "PLAIN"
                    else sasl_bearer(login, secret))
        if protocol == "imap":
            self.conn.until(["* OK"], label)
            self.conn.send(f"a1 AUTHENTICATE {mechanism} {response}\r\n")
            answer = self.conn.until(["a1 "], label)
            expect(answer.startswith("a1 OK"), f"{label}: the IMAP login was refused")
        elif protocol == "pop3":
            self.conn.until(["+OK"], label)
            self.conn.send(f"AUTH {mechanism} {response}\r\n")
            answer = self.conn.line()
            expect(isinstance(answer, str) and answer.startswith("+OK"),
                   f"{label}: the POP3 login was refused")
        elif protocol == "sieve":
            self.conn.until(["OK"], label)
            self.conn.send(f'AUTHENTICATE "{mechanism}" "{response}"\r\n')
            answer = self.conn.until(["OK", "NO", "BYE"], label)
            expect(answer.startswith("OK"), f"{label}: the ManageSieve login was refused")
        elif protocol == "smtp":
            self.conn.until(["220 "], label)
            self.conn.send("EHLO upgrade-matrix.test\r\n")
            self.conn.until(["250 "], label)
            self.conn.send(f"AUTH {mechanism} {response}\r\n")
            answer = self.conn.line()
            expect(isinstance(answer, str) and answer.startswith("235"),
                   f"{label}: the SMTP login was refused")
        else:
            raise GateError(f"{label}: unknown protocol {protocol}")

    def probe(self):
        self.seq += 1
        conn = self.conn
        if self.protocol == "imap":
            tag = f"p{self.seq}"
            conn.send(f"{tag} NOOP\r\n")
            lines = []
            while True:
                line = conn.line()
                if line is None or line is QUIET:
                    return {"lines": lines, "eof": line is None, "tag": tag}
                lines.append(line)
                if line.startswith("* BYE"):
                    rest, closed = conn.rest()
                    return {"lines": lines + rest, "eof": closed, "tag": tag}
                if line.startswith(f"{tag} "):
                    return {"lines": lines, "eof": False, "tag": tag}
        if self.protocol == "pop3":
            conn.send("STAT\r\n")
            line = conn.line()
            if line is None:
                return {"lines": [], "eof": True}
            if line is QUIET:
                return {"lines": [], "eof": False}
            if line.startswith("+OK"):
                return {"lines": [line], "eof": False}
            rest, closed = conn.rest()
            return {"lines": [line, *rest], "eof": closed}
        if self.protocol == "sieve":
            conn.send("LISTSCRIPTS\r\n")
            lines = []
            while True:
                line = conn.line()
                if line is None or line is QUIET:
                    return {"lines": lines, "eof": line is None}
                lines.append(line)
                if line.startswith("OK"):
                    return {"lines": lines, "eof": False}
                if line.startswith(("NO", "BYE")):
                    rest, closed = conn.rest()
                    return {"lines": lines + rest, "eof": closed}
        conn.send(f"MAIL FROM:<{self.sender}>\r\n")
        line = conn.line()
        if line is None:
            return {"lines": [], "eof": True}
        if line is QUIET:
            return {"lines": [], "eof": False}
        if line.startswith("250"):
            conn.send("RSET\r\n")
            conn.until(["250"], self.label)
            return {"lines": [line], "eof": False}
        rest, closed = conn.rest()
        return {"lines": [line, *rest], "eof": closed}

    def ended(self, label):
        expect_ended(self.protocol, self.probe(), f"{label} ({self.label})")

    def closed(self, label):
        expect_closed(self.protocol, self.probe(), f"{label} ({self.label})")

    def kept(self, label):
        transcript = self.probe()
        expect_kept(self.protocol, transcript, f"{label} ({self.label})",
                    tag=transcript.get("tag"))

    def close(self):
        self.conn.close()


class Idle:
    """An IMAP session in IDLE: DONE renews it (Task 5's R3 case)."""

    def __init__(self, port, login, secret, label):
        self.session = MailSession("imap", port, login, secret, login, label)
        conn = self.session.conn
        conn.send("s1 SELECT INBOX\r\n")
        answer = conn.until(["s1 "], label)
        expect(answer.startswith("s1 OK"), f"{label}: SELECT INBOX was refused")
        self.label, self.round = label, 0
        self.start()

    def start(self):
        self.round += 1
        self.tag = f"i{self.round}"
        self.session.conn.send(f"{self.tag} IDLE\r\n")
        self.session.conn.until(["+"], self.label)

    def done(self):
        conn = self.session.conn
        conn.send("DONE\r\n")
        lines = []
        while True:
            line = conn.line()
            if line is None or line is QUIET:
                return {"lines": lines, "eof": line is None, "tag": self.tag}
            lines.append(line)
            if line.startswith("* BYE"):
                rest, closed = conn.rest()
                return {"lines": lines + rest, "eof": closed, "tag": self.tag}
            if line.startswith(f"{self.tag} "):
                return {"lines": lines, "eof": False, "tag": self.tag}

    def drain(self):
        """Read what the session wrote while it was current (IDLE's updates of earlier
        changes), so that what DONE answers is only what follows the credential change."""
        while True:
            line = self.session.conn.line(0.5)
            if line is QUIET:
                return
            expect(line is not None and not line.startswith("* BYE"),
                   f"{self.label}: the session ended before the credential change")

    def ended(self, label):
        expect_ended("idle", self.done(), f"{label} ({self.label})")

    def kept(self, label):
        transcript = self.done()
        expect_kept("idle", transcript, f"{label} ({self.label})", tag=transcript["tag"])
        self.start()

    def close(self):
        self.session.close()


class HttpStream:
    """A plain HTTP connection held open: a WebSocket or an EventSource stream."""

    def __init__(self, port, request, label):
        self.conn = LineConn(port, tls=False)
        self.label = label
        self.conn.send(request)
        status = self.conn.line()
        expect(isinstance(status, str) and status.startswith("HTTP/1.1 "),
               f"{label}: no HTTP status line")
        self.status = int(status.split()[1])
        while True:
            header = self.conn.line()
            expect(isinstance(header, str), f"{label}: the headers did not end")
            if not header:
                break

    def close(self):
        self.conn.close()


class WebSocket(HttpStream):
    def __init__(self, port, authorization, label):
        key = base64.b64encode(os.urandom(16)).decode()
        super().__init__(port, (
            "GET /jmap/ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
            "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Protocol: jmap\r\n"
            f"Authorization: {authorization}\r\n\r\n"), label)

    def send_frame(self, opcode, payload):
        mask = os.urandom(4)
        length = len(payload)
        if length < 126:
            head = struct.pack("!BB", 0x80 | opcode, 0x80 | length)
        elif length < 65536:
            head = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, length)
        else:
            head = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, length)
        self.conn.send(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def take(self, count, timeout):
        while len(self.conn.buffer) < count:
            filled = self.conn.fill(timeout)
            if filled is QUIET or not filled:
                return filled
        data, self.conn.buffer = self.conn.buffer[:count], self.conn.buffer[count:]
        return data

    def frame(self, timeout):
        head = self.take(2, timeout)
        if head is QUIET or head is False:
            return head
        length = head[1] & 0x7F
        if length == 126:
            extra = self.take(2, 5)
            length = struct.unpack("!H", extra)[0] if isinstance(extra, bytes) else None
        elif length == 127:
            extra = self.take(8, 5)
            length = struct.unpack("!Q", extra)[0] if isinstance(extra, bytes) else None
        if length is None:
            return False
        payload = self.take(length, 5) if length else b""
        if not isinstance(payload, bytes):
            return False
        return head[0] & 0x0F, payload

    def next(self, timeout):
        """("output", @type), ("closed", code) or ("quiet",)."""
        while True:
            frame = self.frame(timeout)
            if frame is QUIET:
                return ("quiet",)
            if frame is False:
                return ("closed", None)
            opcode, payload = frame
            if opcode == 0x8:
                return ("closed", struct.unpack("!H", payload[:2])[0]
                        if len(payload) >= 2 else None)
            if opcode == 0x9:
                self.send_frame(0xA, payload)
            elif opcode == 0x1:
                try:
                    kind = json.loads(payload).get("@type")
                except (ValueError, AttributeError):
                    kind = "invalid"
                return ("output", kind)

    def enable_push(self):
        self.send_frame(0x1, json.dumps({"@type": "WebSocketPushEnable",
                                         "dataTypes": ["Mailbox"]}).encode())

    def drain(self):
        while True:
            answer = self.next(0.5)
            if answer[0] == "quiet":
                return None
            if answer[0] == "closed":
                return answer

    def probe(self, trigger=None):
        """A request (or, with `trigger`, a push of the account's change): what came back."""
        closed = self.drain()
        if closed:
            return {"frames": [], "close": closed[1], "eof": True}
        if trigger is None:
            self.send_frame(0x1, json.dumps({
                "@type": "Request", "id": "m", "using": [CORE],
                "methodCalls": [["Core/echo", {"matrix": "probe"}, "c0"]]}).encode())
        else:
            trigger()
        frames = []
        while True:
            answer = self.next(10)
            if answer[0] == "quiet":
                return {"frames": frames, "close": None, "eof": False}
            if answer[0] == "closed":
                return {"frames": frames, "close": answer[1], "eof": True}
            frames.append(answer[1])
            if answer[1] == "Response" or trigger is not None:
                return {"frames": frames, "close": None, "eof": False}


class EventSource(HttpStream):
    def __init__(self, port, authorization, label):
        super().__init__(port, (
            "GET /jmap/eventsource?types=*&closeafter=no HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            f"Accept: text/event-stream\r\nAuthorization: {authorization}\r\n\r\n"), label)

    def next(self, timeout):
        while True:
            line = self.conn.line(timeout)
            if line is QUIET:
                return ("quiet",)
            if line is None or line == "0":
                return ("closed", None)
            if line.startswith("event: ") and line[7:] != "ping":
                return ("output", line[7:])

    def probe(self, trigger):
        while True:
            answer = self.next(0.5)
            if answer[0] == "quiet":
                break
            if answer[0] == "closed":
                return {"events": [], "eof": True}
        trigger()
        answer = self.next(10)
        if answer[0] == "closed":
            return {"events": [], "eof": True}
        return {"events": [answer[1]] if answer[0] == "output" else [], "eof": False}


def close_all(items):
    for item in items:
        item.close()


def basic(user, secret):
    return "Basic " + base64.b64encode(f"{user}:{secret}".encode()).decode()


def xml_answers(body):
    """A schedule-response's per-recipient (address, request-status, calendar-data)."""
    try:
        root = ET.fromstring(body)
    except ET.ParseError:
        raise GateError("the outbox answered a body that does not parse") from None
    answers = {}
    for response in root.iter(f"{{{CALDAV}}}response"):
        href = response.findtext(f"{{{CALDAV}}}recipient/{{{DAV}}}href") or ""
        answers[href.removeprefix("mailto:")] = (
            response.findtext(f"{{{CALDAV}}}request-status") or "",
            (response.findtext(f"{{{CALDAV}}}calendar-data") or "").replace("\r\n ", ""))
    return answers


def busy_event(uid, day, summary="matrix busy"):
    return ("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//upgrade matrix//EN\r\n"
            f"BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20060101T000000Z\r\n"
            f"DTSTART:2006010{day}T100000Z\r\nDTEND:2006010{day}T110000Z\r\n"
            f"SUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")


def proppatch_set(namespace, ical):
    return ('<?xml version="1.0" encoding="utf-8"?>'
            f'<D:propertyupdate xmlns:D="DAV:" xmlns:X="{namespace}"><D:set><D:prop>'
            f"<X:calendar-availability><![CDATA[{ical}]]></X:calendar-availability>"
            "</D:prop></D:set></D:propertyupdate>")


def proppatch_remove(namespace):
    return ('<?xml version="1.0" encoding="utf-8"?>'
            f'<D:propertyupdate xmlns:D="DAV:" xmlns:X="{namespace}"><D:remove><D:prop>'
            "<X:calendar-availability/></D:prop></D:remove></D:propertyupdate>")


def proppatch_mixed(namespace):
    return ('<?xml version="1.0" encoding="utf-8"?>'
            f'<D:propertyupdate xmlns:D="DAV:" xmlns:X="{namespace}"><D:set><D:prop>'
            f"<X:calendar-availability><![CDATA[{VAVAILABILITY}]]></X:calendar-availability>"
            "<D:displayname>Inbox</D:displayname></D:prop></D:set></D:propertyupdate>")


# The masked-address permissions a `0.4.0-beta.1` store's roles never held (enterprise-only
# before upstream 1.1.1) and the role update does not add; the operator adds them to the
# default user role after the role-update start (CHANGELOG-fork.md, Default roles).
# Key-only deliveries the MDN step makes, at most, to find a source id the ordinary account
# does not hold.
MDN_SOURCE_TRIES = 4
MASKED_PERMISSIONS = ("sysMaskedEmailGet", "sysMaskedEmailCreate", "sysMaskedEmailUpdate",
                      "sysMaskedEmailDestroy", "sysMaskedEmailQuery")


def default_user_roles(server):
    """The default user roles, as the administrator reads them: [(id, enabled names)]."""
    found = server.jmap("x:Authentication/get", {"ids": ["singleton"]}).get("list")
    expect(isinstance(found, list) and len(found) == 1,
           "x:Authentication/get did not return the singleton")
    ids = found[0].get("defaultUserRoleIds") or {}
    ids = sorted(ids) if isinstance(ids, dict) else list(ids)
    expect(ids, "the registry names no default user role")
    roles = server.jmap("x:Role/get", {"ids": ids}).get("list")
    expect(isinstance(roles, list) and sorted(role.get("id") for role in roles) == ids,
           "x:Role/get did not return the default user roles")
    return [(role["id"], dict(role.get("enabledPermissions") or {})) for role in roles]


def missing_masked_permissions(server):
    """The masked-address permissions some default user role lacks."""
    missing = set()
    for _, enabled in default_user_roles(server):
        missing |= {name for name in MASKED_PERMISSIONS if not enabled.get(name)}
    return [name for name in MASKED_PERMISSIONS if name in missing]


def require_masked_permissions(server):
    """The masked-address positive control needs the operator's step first."""
    missing = missing_masked_permissions(server)
    expect(not missing, "the masked-address positive control cannot be served: the default "
           f"user role lacks {', '.join(missing)} (CHANGELOG-fork.md, Default roles)")


class MatrixGate(fresh_store.Gate):
    """Task 9's mail boundary checks, reused with the matrix's own accounts and domain."""

    operator_domain = DOMAIN


class Matrix:
    """The control matrix on one running candidate.

    `server` is the lane's running server (a `fresh_store.FreshServer`), `log` the lane's
    logger and `plant(label, kind)` the lane's marker source for the leak scans.
    """

    def __init__(self, server, passkey_client, scratch, log, plant, pop3_port, sieve_port):
        self.server = server
        self.helper = require_helper(passkey_client)
        self.scratch = Path(scratch)
        self.log = log
        self.plant = plant
        self.ports = {"imap": server.imap_port, "pop3": pop3_port, "sieve": sieve_port,
                      "smtp": server.smtp_port}
        self.api = passkeys.Controls(server, self.helper)
        self.rows = []
        self.domain_id = None
        self.master = None
        # Registry ids by fixture name, and the enrolled and pending (protected) ones, for
        # the lane's term-key pass.
        self.ids = {}
        self.protected = []

    # Fixtures, created through the public interfaces only.

    def row(self, case, control, pending, enrolled, effects, evidence=SHIPPING):
        self.rows.append({"case": case, "control": control, "pending": pending,
                          "enrolled": enrolled, "effects": effects, "evidence": evidence})
        self.log(f"matrix: {case}: control {control}; pending {pending}; enrolled {enrolled}; "
                 f"side effects {effects}; {evidence}")

    def account(self, name, password=True, permissions=None):
        """An ordinary user (`password` False: none) of the matrix domain: (id, (user, secret))."""
        username, secret = f"{name}@{DOMAIN}", secrets.token_urlsafe(24)
        self.server.redactor.credentials(username, secret)
        value = {"@type": "User", "name": name, "domainId": self.domain_id,
                 "credentials": {"0": {"@type": "Password", "secret": secret}}
                 if password else {}}
        if permissions:
            value["permissions"] = {"@type": "Merge", "disabledPermissions": {},
                                    "enabledPermissions": {p: True for p in permissions}}
        account_id = self.server.create("Account", value)
        self.ids[name] = account_id
        return account_id, (username, secret)

    def issue(self, username):
        status, raw = self.api.http("/api/vault/setup-token", auth=self.server.admin,
                                    body={"account": username})
        expect(status == 200, f"setup-token for a matrix fixture answered HTTP {status}")
        token = runner.response_string(json.loads(raw), "token", "setup-token")
        self.server.redactor.secret(token)
        return token

    def setup_answer(self, username):
        """The setup-token answer as (\"http\", status, error text or None)."""
        status, raw = self.api.http("/api/vault/setup-token", auth=self.server.admin,
                                    body={"account": username})
        try:
            body = json.loads(raw)
        except ValueError:
            body = {}
        if status == 200 and isinstance(body.get("token"), str):
            self.server.redactor.secret(body["token"])
            return ("http", 200, None), body["token"]
        error = body.get("error") if isinstance(body, dict) else None
        return ("http", status, error if isinstance(error, str) else None), None

    def redeem(self, auth, token):
        reply = self.api.json("/api/vault/setup", body={
            "username": auth[0], "token": token, "password": auth[1]})
        self.server.redactor.secret(runner.response_string(reply, "recovery_key", "setup"))

    def enrolled(self, name):
        """A key account made through the public setup-token and redeem endpoints."""
        account_id, auth = self.account(name, password=False)
        self.protected.append(account_id)
        self.redeem(auth, self.issue(auth[0]))
        return account_id, auth

    def pending(self, name):
        account_id, auth = self.account(name, password=False)
        self.protected.append(account_id)
        self.issue(auth[0])
        return account_id, auth

    def vault(self, endpoint, auth, **fields):
        reply = self.api.json(f"/api/vault/{endpoint}", body={
            "username": auth[0], "password": auth[1], **fields})
        return reply

    def change_password(self, auth):
        new = secrets.token_urlsafe(24)
        self.server.redactor.credentials(auth[0], new)
        self.vault("password", auth, new_password=new)
        return auth[0], new

    def app_password(self, auth, description):
        reply = self.vault("app-password", auth, description=description)
        secret = runner.response_string(reply, "app_password", "app-password")
        self.server.redactor.secret(secret)
        expect(isinstance(reply.get("credential_id"), int), "app-password: no credential id")
        return secret, reply["credential_id"]

    def account_object(self, account_id):
        found = self.server.jmap("x:Account/get", {"ids": [account_id]}).get("list")
        expect(isinstance(found, list) and len(found) == 1,
               "x:Account/get did not return the matrix fixture")
        return found[0]

    def credential_ids(self, account_id):
        return sorted((self.account_object(account_id).get("credentials") or {}).keys())

    def jmap_call(self, method, target, auth, using, **args):
        """(name, arguments) of one JMAP call, the envelope checked."""
        reply = self.api.json("/jmap/", auth=auth, body={
            "using": list(using), "methodCalls": [[method, {"accountId": target, **args},
                                                   "matrix-call"]]})
        replies = reply.get("methodResponses")
        expect(isinstance(replies, list) and len(replies) == 1 and len(replies[0]) == 3
               and replies[0][2] == "matrix-call" and isinstance(replies[0][1], dict),
               f"{method}: unexpected JMAP envelope or call id")
        return replies[0][0], replies[0][1]

    def jmap_calls(self, auth, using, calls):
        """Every (name, arguments) of one JMAP request of several calls, each answer under
        its own call id, in order."""
        reply = self.api.json("/jmap/", auth=auth, body={
            "using": list(using), "methodCalls": [[method, args, call_id]
                                                  for method, args, call_id in calls]})
        replies = reply.get("methodResponses")
        expect(isinstance(replies, list) and all(
            isinstance(entry, list) and len(entry) == 3 and isinstance(entry[1], dict)
            for entry in replies), "unexpected JMAP envelope")
        answered = [entry[2] for entry in replies]
        expected = [call_id for _, _, call_id in calls]
        expect([call_id for call_id in answered if call_id in expected] == expected,
               f"the JMAP answers' call ids {answered} do not keep the request's {expected}")
        return [(entry[0], entry[1], entry[2]) for entry in replies]

    def admin_set(self, kind, update):
        """An administrator's x:<kind>/set update whose refusals are answers, not errors."""
        name, reply = self.jmap_call(f"x:{kind}/set", self.server.account_id,
                                     self.server.admin, (CORE, REGISTRY), update=update)
        expect(name == f"x:{kind}/set", f"x:{kind}/set answered a method error")
        return reply

    def dav(self, path, auth, method="GET", body=None, headers=None):
        return self.api.http(path, auth=auth, method=method,
                             raw=body.encode() if isinstance(body, str) else body,
                             headers=headers)

    # The matrix.

    def run(self):
        self.domain_id = self.server.domain(DOMAIN)
        self.master = self.account("matrix-master", permissions=("impersonate",))[1]
        for check in (self.passkeys_and_masked, self.working_hours, self.setup_precedence,
                      self.resources, self.calendar_reads, self.sessions, self.bearer_sessions,
                      self.mail_boundaries, self.mixed_objects, self.markers):
            try:
                check()
            except RuntimeError as error:
                raise GateError(f"matrix {check.__name__}: {error}") from None
        return self.rows

    def passkeys_and_masked(self):
        require_masked_permissions(self.server)
        self.log("matrix: the default user role holds the five masked-address permissions")
        for label in helper_controls(self.server, self.scratch):
            self.log(f"matrix: {label}")
        labels = passkeys.run_passkey_masked_controls(self.server, self.helper)
        for label in labels:
            self.log(f"matrix: passkey and masked control: {label}")
        self.row("passkey registration and admin writes",
                 "owner registration read back; admin description edit and removal served",
                 "registrationOptions forbidden, Passkey/set notCreated forbidden (admin "
                 "caller); admin credential insert invalidProperties [credentials]",
                 "registrationOptions forbidden, Passkey/set notCreated forbidden (owner); "
                 "admin credential insert invalidProperties [credentials]",
                 "no Passkey row listed after each refusal; the pending fixture still "
                 "redeems")
        self.row("passkey browser and device sign-in",
                 "ordinary browser and device sign-in issue grants that open the mailbox "
                 "and refresh; removal revokes them",
                 "a pending account cannot hold a passkey (registration refused above)",
                 "an enrolled account cannot hold a passkey (registration refused above)",
                 "revoked grants refuse refresh (invalid_grant)")
        self.row("passkey sign-in submit for a protected account",
                 "as above",
                 "{\"type\":\"failure\"}, no grant (za suite upgrade_passkey_masked, a "
                 "passkey planted beside a markerless pending record)",
                 "{\"type\":\"failure\"}, no grant (za suite, planted passkey)",
                 "no consent handle or grant issued",
                 evidence="prepared fixture: the shipping binary cannot give a protected "
                          "account a passkey")
        self.row("masked address setup and delivery",
                 "ordinary create; disabled and expired refused 550, enabled delivered; "
                 "enrolled organizer's invitation reaches an eligible masked address",
                 "MaskedEmail/set notCreated forbidden (admin caller)",
                 "MaskedEmail/set notCreated forbidden (owner)",
                 "no MaskedEmail row listed after the refusal")
        self.row("passkey helper", "the helper drives every passkey step above",
                 "n/a", "n/a",
                 "a missing helper is refused before any request; a failing helper fails "
                 "its step")

    # Working hours.

    def settings(self, target, auth):
        name, reply = self.jmap_call("x:CalendarSettings/get", target, auth, (CORE, REGISTRY))
        rows = reply.get("list") if name == "x:CalendarSettings/get" else None
        expect(isinstance(rows, list) and len(rows) == 1,
               "x:CalendarSettings/get did not return the singleton")
        return rows[0].get("workingHours")

    def set_hours(self, target, auth, patch):
        """The x:CalendarSettings/set answer: ("updated",) or ("notUpdated", type, description)."""
        name, reply = self.jmap_call("x:CalendarSettings/set", target, auth, (CORE, REGISTRY),
                                     update={"singleton": patch})
        expect(name == "x:CalendarSettings/set", "x:CalendarSettings/set answered a method "
               "error")
        updated, failed = reply.get("updated") or {}, reply.get("notUpdated") or {}
        if len(updated) == 1 and not failed:
            return ("updated",)
        if len(failed) == 1 and not updated:
            failure = next(iter(failed.values()))
            return ("notUpdated", failure.get("type"), failure.get("description"))
        return ("invalid",)

    def proppatch(self, auth, owner, body):
        status, _ = self.dav(f"/dav/itip/{quote(owner)}/inbox/", auth, "PROPPATCH", body,
                             {"Content-Type": "application/xml"})
        return ("http", status)

    def working_hours(self):
        plain_id, plain = self.account("hours-plain")
        key_id, key = self.enrolled("hours-key")
        pending_id, pending = self.pending("hours-pending")
        admin = self.server.admin
        master = (f"{pending[0]}%{self.master[0]}", self.master[1])
        refusal = ("notUpdated", "forbidden", HOURS_REFUSAL)

        # Positive controls: the ordinary account sets, reads and clears its hours over JMAP,
        # and sets them over DAV in both namespaces.
        expect_served(self.set_hours(plain_id, plain, {"workingHours": PRIVATE_HOURS}),
                      ("updated",), "ordinary JMAP set")
        stored = json.dumps(self.settings(plain_id, plain))
        expect("Lisbon" in stored and "08:15" in stored,
               "ordinary JMAP set: the hours did not read back")
        expect_served(self.set_hours(plain_id, plain, {"workingHours": DEFAULT_HOURS}),
                      ("updated",), "ordinary JMAP clear")
        cleared = self.settings(plain_id, plain)
        expect(not any(marker in json.dumps(cleared) for marker in HOURS_MARKERS)
               and cleared.get("enable") is False and not cleared.get("slots"),
               "ordinary JMAP clear: private fields remained")
        for namespace in (CALDAV, CALENDARSERVER):
            expect_served(self.proppatch(plain, plain[0],
                                         proppatch_set(namespace, VAVAILABILITY)),
                          ("http", 207), f"ordinary DAV set ({namespace})")
            expect("08:15" in json.dumps(self.settings(plain_id, plain)),
                   f"ordinary DAV set ({namespace}): the hours did not read back")
            expect_served(self.set_hours(plain_id, plain, {"workingHours": DEFAULT_HOURS}),
                          ("updated",), "ordinary JMAP clear after DAV")
        self.log("matrix: working hours: ordinary JMAP set, read and clear and DAV set in "
                 "both namespaces served")

        # Refusals: enrolled (owner and administrator) and pending (administrator), each
        # change and no-op, then a readback.
        for target, auth, who in ((key_id, key, "enrolled owner"),
                                  (key_id, admin, "administrator of the enrolled account"),
                                  (pending_id, admin, "administrator of the pending account")):
            before = self.settings(target, admin)
            for patch in ({"workingHours": PRIVATE_HOURS}, {"workingHours": DEFAULT_HOURS},
                          {"workingHours/enable": False}):
                observed = self.set_hours(target, auth, patch)
                expect_refused(observed[:2], refusal[:2], f"{who}: x:CalendarSettings/set")
                if auth is key:
                    expect_refused(observed, refusal, f"{who}: x:CalendarSettings/set")
            expect_unchanged(before, self.settings(target, admin),
                             f"{who}: x:CalendarSettings/set")
        for target, auth, owner, who, bodies in (
                (key_id, key, key[0], "enrolled owner",
                 (VAVAILABILITY, WHOLE_WEEK, None)),
                (pending_id, master, pending[0], "pending account's master-user session",
                 (VAVAILABILITY, WHOLE_WEEK, None))):
            before = self.settings(target, admin)
            for namespace in (CALDAV, CALENDARSERVER):
                for ical in bodies:
                    body = (proppatch_remove(namespace) if ical is None
                            else proppatch_set(namespace, ical))
                    expect_refused(self.proppatch(auth, owner, body), ("http", 403),
                                   f"{who}: PROPPATCH ({namespace})")
                if auth is key:
                    for body in (proppatch_set(namespace, INVALID_CALENDAR),
                                 proppatch_mixed(namespace)):
                        expect_refused(self.proppatch(auth, owner, body), ("http", 207),
                                       f"{who}: malformed or mixed PROPPATCH keeps upstream's "
                                       "multistatus")
            expect_unchanged(before, self.settings(target, admin), f"{who}: PROPPATCH")
        self.row("working hours, JMAP set and clear",
                 "ordinary owner sets, reads back and clears to the default value",
                 "notUpdated forbidden for the administrator, change and no-op",
                 "notUpdated forbidden with the policy description for the owner and the "
                 "administrator, change and no-op",
                 "x:CalendarSettings/get unchanged after each refusal")
        self.row("working hours, scheduling-inbox PROPPATCH",
                 "ordinary set in both namespaces 207 and read back",
                 "403 in both namespaces, set, whole-week set and remove, through a master-"
                 "user session",
                 "403 in both namespaces, set, whole-week set and remove; malformed and mixed "
                 "keep 207",
                 "x:CalendarSettings/get unchanged after each refusal")

    # Setup precedence.

    def setup_precedence(self):
        account_id, auth = self.account("precedence")
        key_id, _, _ = self.api.register(account_id, auth)
        mask_id, _ = self.api.mask(account_id, auth, enable=False)
        expect_served(self.set_hours(account_id, auth, {"workingHours": PRIVATE_HOURS}),
                      ("updated",), "precedence fixture's hours")

        def refused(expected, step):
            before = self.credential_ids(account_id)
            observed, _ = self.setup_answer(auth[0])
            expect_refused(observed, ("http", 409, expected), f"setup precedence: {step}")
            expect_unchanged(before, self.credential_ids(account_id),
                             f"setup precedence: {step}")

        refused(CREDENTIALS_CONFLICT, "passkey, masked address and hours")
        self.api.remove_passkey(account_id, auth, key_id)
        refused(MASKED_CONFLICT, "passkey removed")
        destroyed = self.api.jmap("x:MaskedEmail/set", account_id, auth=auth, destroy=[mask_id])
        expect(destroyed.get("destroyed") == [mask_id], "the masked address was not removed")
        refused(HOURS_CONFLICT, "masked address removed")
        expect_served(self.set_hours(account_id, auth, {"workingHours/enable": False}),
                      ("updated",), "precedence fixture's hours disabled")
        refused(HOURS_CONFLICT, "hours disabled but kept")
        expect_served(self.set_hours(account_id, auth, {"workingHours": DEFAULT_HOURS}),
                      ("updated",), "precedence fixture's hours cleared")
        refused(CREDENTIALS_CONFLICT, "hours cleared, password kept")
        self.server.update("Account", account_id, {"credentials": {}})
        observed, token = self.setup_answer(auth[0])
        expect_served(observed, ("http", 200, None), "setup precedence: every blocker removed")
        self.redeem(auth, token)
        status, _ = self.api.http("/jmap/session", auth=auth)
        expect(status == 200, "setup precedence: the redeemed account cannot sign in")
        self.row("setup precedence", "issuance and redemption once every blocker is removed",
                 "redemption with blockers planted after issuance (za suite overlapping_"
                 "blockers_keep_their_order)",
                 "n/a (issuance precedes enrolment)",
                 "credentials unchanged after each 409; texts in table order: "
                 f"{CREDENTIALS_CONFLICT} (passkey), {MASKED_CONFLICT}, {HOURS_CONFLICT} "
                 f"(also when only disabled), {CREDENTIALS_CONFLICT} (password)")
        self.row("setup redemption precedence", "as above",
                 "the same 409 texts at redemption, the pending record unchanged",
                 "n/a", "vault revision and token hash unchanged",
                 evidence="prepared fixture: a pending account cannot gain a blocker on the "
                          "shipping binary")

    # Resources.

    def resources(self):
        plain_id, _ = self.account("resource-plain")
        key_id, _ = self.enrolled("resource-key")
        pending_id, _ = self.pending("resource-pending")
        rooms = {}
        for kind in ("room", "equipment"):
            name = f"matrix-{kind}"
            rooms[kind] = self.server.create("Account", {
                "@type": "Resource", "name": name, "domainId": self.domain_id,
                "kind": kind})
            expect(self.account_object(rooms[kind]).get("@type") == "Resource",
                   f"the {kind} resource did not read back")
            observed, _ = self.setup_answer(f"{name}@{DOMAIN}")
            expect_refused(observed, ("http", 409, RESOURCE_CONFLICT), f"{kind} enrolment")
            expect(self.account_object(rooms[kind]).get("@type") == "Resource",
                   f"{kind} enrolment: the resource changed")
        result = self.admin_set("Account", {plain_id: {
            "description": "Matrix resource control"}})
        expect_served(tuple(sorted(result.get("updated") or {})), (plain_id,),
                      "an authorized account edit")
        for account_id, who in ((plain_id, "ordinary"), (pending_id, "pending"),
                                (key_id, "enrolled")):
            result = self.admin_set("Account", {account_id: {
                "@type": "Resource", "kind": "room"}})
            failure = (result.get("notUpdated") or {}).get(account_id) or {}
            observed = (failure.get("type"), tuple(failure.get("properties") or ()),
                        failure.get("description"))
            expect_refused(observed, ("invalidProperties", ("@type",), TYPE_REFUSAL),
                           f"{who} conversion to a resource")
            expect(account_id not in (result.get("updated") or {})
                   and self.account_object(account_id).get("@type") == "User",
                   f"{who} conversion to a resource: the account changed")
        self.row("resource enrolment", "room and equipment resources created and listed",
                 "n/a (a resource has no setup)",
                 f"setup-token 409 {RESOURCE_CONFLICT} for a room and an equipment",
                 "each resource still a resource")
        self.row("conversion to a resource",
                 "an authorized account edit (description) served",
                 "notUpdated invalidProperties [@type], upstream's description",
                 "notUpdated invalidProperties [@type], upstream's description (also for "
                 "an ordinary account)",
                 "each account still a user")

    # Calendar reads and withheld scheduling data.

    def singleton(self, kind):
        found = self.server.jmap(f"x:{kind}/get", {"ids": ["singleton"]}).get("list")
        expect(isinstance(found, list) and len(found) == 1,
               f"x:{kind}/get did not return the singleton")
        return found[0]

    def share_free_busy(self, value):
        previous = self.singleton("Calendar").get("shareFreeBusy")
        self.server.update("Calendar", "singleton", {"shareFreeBusy": value})
        self.server.create("Action", {"@type": "ReloadSettings"})
        return previous

    def availability(self, actor_id, actor, principal_id):
        name, reply = self.jmap_call("Principal/getAvailability", actor_id, actor,
                                     (CORE, PRINCIPALS, AVAILABILITY, CALENDARS),
                                     id=principal_id, utcStart="2006-01-01T00:00:00Z",
                                     utcEnd="2006-01-08T00:00:00Z")
        expect(name == "Principal/getAvailability",
               "Principal/getAvailability answered a method error")
        return json.dumps(reply)

    def outbox(self, sender, targets):
        stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
        later = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(time.time() + 100 * 3600))
        body = ("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//upgrade matrix//EN\r\n"
                "METHOD:REQUEST\r\nBEGIN:VFREEBUSY\r\nUID:matrix-freebusy\r\n"
                f"DTSTAMP:{stamp}\r\nDTSTART:{stamp}\r\nDTEND:{later}\r\n"
                f"ORGANIZER:mailto:{sender[0]}\r\n"
                + "".join(f"ATTENDEE:mailto:{target}\r\n" for target in targets)
                + "END:VFREEBUSY\r\nEND:VCALENDAR\r\n")
        status, raw = self.dav(f"/dav/itip/{quote(sender[0])}/outbox/", sender, "POST", body,
                               {"Content-Type": "text/calendar; charset=utf-8"})
        expect(status == 200, f"the outbox answered HTTP {status}")
        return xml_answers(raw)

    def calendar_reads(self):
        key_id, key = self.enrolled("reads-key")
        grantee_id, grantee = self.enrolled("reads-grantee")
        stranger_id, stranger = self.account("reads-stranger")
        plain_id, plain = self.account("reads-plain")
        previous = self.share_free_busy(True)
        try:
            path = f"/dav/cal/{quote(key[0])}/matrix-shared/"
            status, _ = self.dav(path, key, "MKCALENDAR")
            expect(status == 201, f"MKCALENDAR of the shared calendar answered HTTP {status}")
            for base, auth, uid, day in ((path, key, "matrix-key-busy", 2),
                                         (f"/dav/cal/{quote(plain[0])}/default/", plain,
                                          "matrix-plain-busy", 4)):
                status, _ = self.dav(f"{base}{uid}.ics", auth, "PUT", busy_event(uid, day),
                                     {"Content-Type": "text/calendar"})
                expect(status == 201, f"the busy event PUT answered HTTP {status}")
            # A grant names a pinned contact (key-pinning spec 6; fresh_store's sharing).
            found = self.vault("contacts/lookup", key, address=grantee[0])
            expect(isinstance(found.get("fingerprint"), str) and found["fingerprint"],
                   "contacts/lookup returned no fingerprint")
            pinned = self.vault("contacts/pin", key, address=grantee[0],
                                fingerprint=found["fingerprint"])
            expect(pinned.get("ok") is True, "contacts/pin did not pin the grantee")
            granted = self.vault("shares/grant", key, calendar="matrix-shared",
                                 address=grantee[0], level="view")
            expect(granted.get("ok") is True, "shares/grant did not grant the calendar")
            expect_served(self.set_hours(plain_id, plain, {"workingHours": PRIVATE_HOURS}),
                          ("updated",), "the ordinary control's hours")

            # The ordinary control: its hours and busy time are served.
            control = self.availability(stranger_id, stranger, plain_id)
            expect("unavailable" in control and "2006-01-04T10:00:00Z" in control,
                   "Principal/getAvailability of the ordinary control lacks its schedule")
            answer = self.outbox(stranger, [key[0], plain[0]])
            status, data = answer.get(plain[0], ("", ""))
            expect(status.startswith("2.0") and "BUSY-UNAVAILABLE" in data,
                   "the outbox free/busy of the ordinary control lacks its hours")

            # The key owner: its own busy time is read by the owner's keyed REPORT and
            # withheld from availability and scheduling lookups.
            report = ('<?xml version="1.0"?><A:free-busy-query xmlns:A="urn:ietf:params:xml:'
                      'ns:caldav"><A:time-range start="20060101T000000Z" '
                      'end="20060108T000000Z"/></A:free-busy-query>')
            status, raw = self.dav(path, key, "REPORT", report)
            text = raw.decode("utf-8", "replace")
            expect_served(("http", status, "20060102T100000Z/20060102T110000Z" in text),
                          ("http", 200, True), "the owner's free-busy REPORT")
            expect("BUSY-UNAVAILABLE" not in text, "the owner's REPORT shows hours")
            status, raw = self.dav(path, grantee, "REPORT", report)
            text = raw.decode("utf-8", "replace")
            expect_refused(("http", status, "FREEBUSY:" in text), ("http", 200, False),
                           "the grantee's free-busy REPORT of the key calendar")
            for actor_id, actor, who in ((key_id, key, "owner"), (grantee_id, grantee,
                                                                    "grantee"),
                                         (stranger_id, stranger, "unrelated caller")):
                text = self.availability(actor_id, actor, key_id)
                expect_refused(("unavailable" in text, "2006-01-02T10:00:00Z" in text),
                               (False, False), f"getAvailability of the key owner by the {who}")
            for sender, who in ((key, "owner"), (grantee, "grantee"),
                                (stranger, "unrelated caller")):
                status, data = self.outbox(sender, [key[0]]).get(key[0], ("", ""))
                expect_refused((status[:3], data), ("3.7", ""),
                               f"the outbox free/busy of the key owner asked by the {who}")
        finally:
            self.share_free_busy(previous)
        self.row("allowed calendar reads and withheld scheduling data (shareFreeBusy on)",
                 "the ordinary control's busy time and hours in getAvailability and the "
                 "outbox (2.0, BUSY-UNAVAILABLE)",
                 "the read funnel withholds a pending account's planted schedule (za suite "
                 "read_funnel_withholds_a_pending_account)",
                 "the owner's keyed free-busy REPORT keeps its busy period; the keyed "
                 "grantee's REPORT has none; getAvailability shows no own period or hours "
                 "to the owner, grantee or unrelated caller; the outbox "
                 "answers 3.7 with no data",
                 "shareFreeBusy restored")

    # Sessions and credential changes.

    def mail_sessions(self, login, secret, sender, label, protocols=("imap", "pop3", "sieve",
                                                                       "smtp"),
                      mechanism="PLAIN"):
        return [MailSession(protocol, self.ports[protocol], login, secret, sender,
                            f"{label} {protocol}", mechanism) for protocol in protocols]

    def mailbox_change(self, account_id, auth):
        """A state change of the account (a mailbox create), as its own keyless call."""
        def trigger():
            name, _ = self.jmap_call("Mailbox/set", account_id, auth, (CORE, MAIL),
                                     create={"m": {"name": f"matrix {uuid.uuid4().hex}"}})
            expect(name == "Mailbox/set", "the state change trigger was refused")
        return trigger

    def streams(self, authorization, label):
        socket_ = WebSocket(self.server.http_port, authorization, f"{label} WebSocket")
        expect(socket_.status == 101, f"{label}: the WebSocket was not admitted")
        socket_.enable_push()
        push = WebSocket(self.server.http_port, authorization, f"{label} WebSocket push")
        expect(push.status == 101, f"{label}: the WebSocket was not admitted")
        push.enable_push()
        events = EventSource(self.server.http_port, authorization, f"{label} EventSource")
        expect(events.status == 200, f"{label}: the EventSource was not admitted")
        return socket_, push, events

    def streams_served(self, streams, trigger, label):
        socket_, push, events = streams
        expect_kept("websocket", socket_.probe(), f"{label} WebSocket request")
        expect_kept("websocket", push.probe(trigger), f"{label} WebSocket push")
        expect_kept("eventsource", events.probe(trigger), f"{label} EventSource push")

    def streams_ended(self, streams, trigger, label):
        socket_, push, events = streams
        expect_ended("websocket", socket_.probe(), f"{label} WebSocket request")
        expect_ended("websocket", push.probe(trigger), f"{label} WebSocket push")
        expect_ended("eventsource", events.probe(trigger), f"{label} EventSource push")

    def basic_status(self, auth):
        status, _ = self.api.http("/jmap/session", auth=auth)
        return ("http", status)

    def sessions(self):
        key_id, key = self.enrolled("sessions-key")
        plain_id, plain = self.account("sessions-plain")
        first, first_id = self.app_password(key, "matrix first")
        second, _ = self.app_password(key, "matrix second")
        opened = []
        try:
            # Positive controls: every session of the key account and the ordinary control
            # is served, and HTTP Basic admits the current password (cached by this call).
            primary = self.mail_sessions(key[0], key[1], key[0], "key password")
            idle = Idle(self.ports["imap"], key[0], key[1], "key password IDLE")
            app_one = self.mail_sessions(key[0], first, key[0], "first app password",
                                         ("imap", "pop3"))
            app_two = self.mail_sessions(key[0], second, key[0], "second app password",
                                         ("imap", "pop3"))
            ordinary = self.mail_sessions(plain[0], plain[1], plain[0], "ordinary password",
                                          ("imap", "pop3", "sieve"))
            # Upstream states no outcome for an ordinary SMTP session at a password change;
            # it is opened and served before, and its later outcome is not asserted.
            ordinary_smtp = self.mail_sessions(plain[0], plain[1], plain[0],
                                               "ordinary password", ("smtp",))
            opened += [*primary, idle, *app_one, *app_two, *ordinary, *ordinary_smtp]
            trigger = self.mailbox_change(key_id, key)
            streams = self.streams(basic(*key), "key password")
            opened += streams
            plain_trigger = self.mailbox_change(plain_id, plain)
            plain_streams = self.streams(basic(*plain), "ordinary password")
            opened += plain_streams
            expect_served(self.basic_status(key), ("http", 200), "HTTP Basic, current password")
            for session in (*primary, *app_one, *app_two, *ordinary, *ordinary_smtp):
                session.kept("before any change")
            idle.kept("before any change")
            self.streams_served(streams, trigger, "before any change")
            self.streams_served(plain_streams, plain_trigger, "before any change (ordinary)")

            # An unrelated vault write keeps every session.
            self.app_password(key, "matrix unrelated")
            for session in (*primary, *app_one, *app_two):
                session.kept("an unrelated vault write")
            idle.kept("an unrelated vault write")
            self.streams_served(streams, trigger, "an unrelated vault write")

            # Revoking the first app password ends its sessions only.
            expect_served(self.basic_status((key[0], first)), ("http", 200),
                          "HTTP Basic, first app password")
            idle.drain()
            self.vault("app-password/revoke", key, credential_id=first_id)
            for session in app_one:
                session.ended("the app password's revocation")
            for session in (*primary, *app_two):
                session.kept("another app password's revocation")
            expect_refused(self.basic_status((key[0], first)), ("http", 401),
                           "HTTP Basic, revoked app password (cached before)")

            # A password change ends the password's sessions; the second app password's stay.
            old = key
            idle.drain()
            key = self.change_password(key)
            for session in primary:
                session.ended("a password change")
            idle.ended("a password change")
            self.streams_ended(streams, self.mailbox_change(key_id, key), "a password change")
            for session in app_two:
                session.kept("a password change (an app password's session)")
            expect_refused(self.basic_status(old), ("http", 401),
                           "HTTP Basic, the old password (cached before)")
            expect_served(self.basic_status(key), ("http", 200), "HTTP Basic, the new password")
            for protocol in ("ws", "es"):
                stream = (WebSocket if protocol == "ws" else EventSource)(
                    self.server.http_port, basic(*old), f"old password {protocol}")
                opened.append(stream)
                expect_refused(("http", stream.status), ("http", 401),
                               f"stream admission with the old password ({protocol})")

            # The ordinary control follows upstream (CHANGELOG 1.2.x, Security: open IMAP,
            # POP3, ManageSieve, WebSocket and EventSource sessions end when the account's
            # password changes).
            new_plain = secrets.token_urlsafe(24)
            self.server.redactor.credentials(plain[0], new_plain)
            self.server.update("Account", plain_id, {"credentials": {
                "0": {"@type": "Password", "secret": new_plain}}})
            plain = (plain[0], new_plain)
            for session in ordinary:
                session.closed("an ordinary account's password change (upstream)")
            socket_, push, events = plain_streams
            expect_closed("websocket", socket_.probe(), "ordinary password change WebSocket")
            expect_closed("websocket", push.probe(self.mailbox_change(plain_id, plain)),
                          "ordinary password change WebSocket push")
            expect_closed("eventsource", events.probe(self.mailbox_change(plain_id, plain)),
                          "ordinary password change EventSource")
        finally:
            close_all(opened)
        self.version_zero()
        self.row("credential change on live sessions (password)",
                 "every session served before; the ordinary control's IMAP, POP3, "
                 "ManageSieve, WebSocket and EventSource sessions end at its password change "
                 "(upstream; its SMTP session's outcome is not stated upstream and not "
                 "asserted)",
                 "pre-setup master-user sessions end at their next command after setup "
                 "(below)",
                 "IMAP * BYE, IDLE DONE * BYE, POP3 close, ManageSieve NO and close, SMTP "
                 "421, WebSocket request and push 1008, EventSource end; an app password's "
                 "sessions kept",
                 "HTTP Basic: the old password 401 after being cached, the new one 200; "
                 "stream admission with the old password 401")
        self.row("credential change on live sessions (app password, vault write)",
                 "an unrelated vault write keeps every session",
                 "n/a",
                 "a revoked app password's IMAP and POP3 sessions end; the password's and "
                 "the other app password's stay",
                 "HTTP Basic with the revoked app password 401 after being cached")

    def version_zero(self):
        """Setting an account up ends the sessions it had while it was ordinary, master-user
        sessions included; the ordinary control's stay."""
        target_id, target = self.account("sessions-zero", password=False)
        _, control = self.account("sessions-zero-plain", password=False)
        master = self.master
        target_login = f"{target[0]}%{master[0]}"
        control_login = f"{control[0]}%{master[0]}"
        opened = []
        try:
            sessions = self.mail_sessions(target_login, master[1], target[0], "pre-setup master")
            controls = self.mail_sessions(control_login, master[1], control[0],
                                          "ordinary master")
            opened += sessions + controls
            streams = self.streams(basic(target_login, master[1]), "pre-setup master")
            opened += streams
            trigger = self.mailbox_change(target_id, (target_login, master[1]))
            for session in sessions + controls:
                session.kept("a master-user session")
            self.streams_served(streams, trigger, "a master-user session")
            self.redeem(target, self.issue(target[0]))
            for session in sessions:
                session.ended("the account's setup")
            self.streams_ended(streams, self.mailbox_change(target_id, target),
                               "the account's setup")
            for session in controls:
                session.kept("an ordinary account's master-user session")
        finally:
            close_all(opened)

    def grant_ids(self, account_id):
        ids = self.server.jmap("x:OAuthGrant/query", {"filter": {"accountId": account_id}})
        expect(isinstance(ids.get("ids"), list), "x:OAuthGrant/query returned no ids")
        return ids["ids"]

    def oauth_client(self):
        if not any(client.get("clientId") == OAUTH_CLIENT
                   for client in self.server.objects("OAuthClient")):
            self.server.create("OAuthClient", {
                "clientId": OAUTH_CLIENT, "redirectUris": {OAUTH_REDIRECT: True},
                "scopes": {"calendars": True, "mail": True},
                "grantTypes": {"authorizationCode": True, "refreshToken": True}})

    def sign_in(self, auth):
        """A browser sign-in through the public endpoints: its access token."""
        verifier = secrets.token_urlsafe(48)
        challenge = base64.urlsafe_b64encode(
            hashlib.sha256(verifier.encode()).digest()).decode().rstrip("=")
        query = urlencode({"response_type": "code", "client_id": OAUTH_CLIENT,
                           "redirect_uri": OAUTH_REDIRECT, "scope": OAUTH_SCOPE,
                           "code_challenge": challenge, "code_challenge_method": "S256",
                           "state": "matrix"})
        answer = self.api.json("/api/auth", body={
            "type": "authCode", "accountName": auth[0], "accountSecret": auth[1],
            "query": query, "consent": True})
        expect(answer.get("type") == "authenticated", "the browser sign-in was refused")
        codes = parse_qs(urlsplit(answer.get("location") or "").query).get("code")
        expect(codes and len(codes) == 1, "the browser sign-in's redirect carries no code")
        self.server.redactor.secret(codes[0])
        issued = self.api.json("/auth/token", form={
            "grant_type": "authorization_code", "client_id": OAUTH_CLIENT,
            "redirect_uri": OAUTH_REDIRECT, "code": codes[0], "code_verifier": verifier})
        token = runner.response_string(issued, "access_token", "token endpoint")
        self.server.redactor.secret(token)
        if isinstance(issued.get("refresh_token"), str):
            self.server.redactor.secret(issued["refresh_token"])
        return token

    def bearer_sessions(self):
        """Browser token sessions end at the token's signed expiry, at its grant's
        revocation and at a password change. Ordinary bearer sessions are served while
        current; their outcome past the expiry follows upstream, which states none for a
        token's expiry, so it is not asserted."""
        self.oauth_client()
        key_id, key = self.enrolled("bearer-key")
        _, plain = self.account("bearer-plain")
        previous = self.singleton("OidcProvider").get("accessTokenExpiry")
        opened = []
        try:
            self.server.update("OidcProvider", "singleton",
                               {"accessTokenExpiry": SHORT_TOKEN_MS})
            self.server.create("Action", {"@type": "ReloadSettings"})
            short = self.sign_in(key)
            expiry = time.monotonic() + SHORT_TOKEN_MS / 1000
            plain_short = self.sign_in(plain)
            keyless = self.mail_sessions(key[0], short, key[0], "short bearer",
                                         ("sieve",), "OAUTHBEARER")
            controls = self.mail_sessions(plain[0], plain_short, plain[0],
                                          "ordinary short bearer", ("sieve",), "OAUTHBEARER")
            streams = self.streams(f"Bearer {short}", "short bearer")
            opened += keyless + controls + list(streams)
            trigger = self.mailbox_change(key_id, key)
            for session in keyless + controls:
                session.kept("a current bearer")
            self.streams_served(streams, trigger, "a current bearer")
            while time.monotonic() + KEEPALIVE + SMTP_LEAD < expiry:
                time.sleep(KEEPALIVE)
                for session in keyless + controls:
                    session.kept("a current bearer, kept alive")
                self.streams_served(streams, trigger, "a current bearer, kept alive")
            time.sleep(max(0.0, expiry - SMTP_LEAD - time.monotonic()))
            late = self.mail_sessions(key[0], short, key[0], "short bearer", ("smtp",),
                                      "OAUTHBEARER")
            late_controls = self.mail_sessions(plain[0], plain_short, plain[0],
                                               "ordinary short bearer", ("smtp",),
                                               "OAUTHBEARER")
            opened += late + late_controls
            keyless += late
            controls += late_controls
            for session in keyless + controls:
                session.kept("a current bearer, shortly before its expiry")
            self.streams_served(streams, trigger, "a current bearer, shortly before its expiry")
            time.sleep(max(0.0, expiry - time.monotonic()) + 5)
            for session in keyless:
                session.ended("the bearer's signed expiry")
            self.streams_ended(streams, trigger, "the bearer's signed expiry")
        finally:
            close_all(opened)
            self.server.update("OidcProvider", "singleton",
                               {"accessTokenExpiry": previous})
            self.server.create("Action", {"@type": "ReloadSettings"})

        opened = []
        try:
            before = set(self.grant_ids(key_id))
            revoked = self.sign_in(key)
            first_grant = set(self.grant_ids(key_id)) - before
            expect(len(first_grant) == 1, "the sign-in did not add one grant")
            changed = self.sign_in(key)
            first = self.streams(f"Bearer {revoked}", "revoked bearer")
            second = self.streams(f"Bearer {changed}", "password-changed bearer")
            opened += list(first) + list(second)
            trigger = self.mailbox_change(key_id, key)
            self.streams_served(first, trigger, "a current bearer")
            self.streams_served(second, trigger, "a current bearer")
            grant = first_grant.pop()
            result = self.server.jmap("x:OAuthGrant/set", {"destroy": [grant]})
            expect(result.get("destroyed") == [grant], "the grant was not revoked")
            self.streams_ended(first, trigger, "the grant's revocation")
            self.streams_served(second, trigger, "another grant's revocation")
            key = self.change_password(key)
            self.streams_ended(second, self.mailbox_change(key_id, key), "a password change")
        finally:
            close_all(opened)
        self.row("browser token sessions",
                 "every session, the ordinary bearer's ManageSieve and SMTP included, "
                 "served while its token is current (the ordinary outcome past the expiry "
                 "is upstream's and not asserted)",
                 "n/a (a pending account cannot sign in)",
                 "ManageSieve, SMTP, WebSocket and EventSource end at the signed expiry; "
                 "WebSocket and EventSource end at the grant's revocation (the other "
                 "grant's stay) and at a password change",
                 "the access-token lifetime restored")

    # Task 9's mail boundaries, with the matrix's own accounts.

    def mail_boundaries(self):
        gate = MatrixGate(self.server, self.log)
        gate.domain_id = self.domain_id
        plain_id, plain = self.account("mail-plain")
        key_id, key = self.enrolled("mail-key")
        pending_id, _ = self.pending("mail-pending")
        gate.users = {fresh_store.ORDINARY: plain, fresh_store.ALPHA: key}
        gate.mail_ids = {fresh_store.ORDINARY: plain_id, fresh_store.ALPHA: key_id}
        subject = f"Fresh SMTP matrix {uuid.uuid4().hex}"
        raw = fresh_store.nested_message(plain[0], key[0], subject,
                                         fresh_store.binary_attachment("matrix"))
        gate.submit(fresh_store.ORDINARY, [plain[0], key[0]], raw)
        gate.wait_for_drain()
        gate.check_managed_rule()
        gate.check_mdn()

        def deliver_key_only(key_subject):
            gate.submit(fresh_store.ORDINARY, [key[0]], fresh_store.nested_message(
                plain[0], key[0], key_subject, fresh_store.binary_attachment("matrix")))
            gate.wait_for_drain()
        self.mdn_inaccessible_source(deliver_key_only, plain_id, plain, key_id, key)
        for method, arguments in (
                ("MDN/parse", {"blobIds": ["matrix-unknown-blob"]}),
                ("MDN/send", {"identityId": pending_id, "send": {"k1": {
                    "forEmailId": pending_id, "subject": "Matrix receipt",
                    "disposition": {"actionMode": "manual-action",
                                    "sendingMode": "mdn-sent-manually",
                                    "type": "displayed"}}}})):
            name, reply = self.jmap_call(method, pending_id, self.server.admin,
                                         (CORE, MAIL, MDN), **arguments)
            expect_refused((name, reply.get("type")), ("error", "forbidden"),
                           f"{method} on the pending account")
        gate.check_ranges()
        gate.check_queue_matrix()
        self.row("MDN", "the ordinary account's parse served (its key co-recipient's blob in "
                        "notFound) and offered in its session; the administrator's parse of "
                        "ordinary mail served; the ordinary account's send for a message "
                        "only its key co-recipient holds (its id not found in the ordinary "
                        "account) answered notSent notFound \"Email not found.\"",
                 "MDN/parse and MDN/send forbidden for the administrator on the pending "
                 "account",
                 "MDN/parse and MDN/send forbidden for the owner and the administrator; MDN "
                 "not offered in the owner's session",
                 "after the ordinary send for the inaccessible source: no follow-up Email/set "
                 "update, the key co-recipient's message without $mdnsent, the ordinary "
                 "account's Email state and the queue unchanged")
        self.row("byte ranges", "ordinary 206, If-Range and 416 kept",
                 "n/a (a pending account holds no message)",
                 "sealed slices match the decrypted bytes; keyless and foreign reads carry "
                 "no validator, size or content",
                 "n/a")
        self.row("queued blobs", "the queue grant reads a held message; FetchAnyBlob reads "
                                 "the delivered copy by its superuser-class id",
                 "n/a", "the queue id refused to the sender, the key recipient and the "
                        "operator while queued and to the queue grant after delivery",
                 "n/a")
        self.row("managed mail rules", "the ordinary account's filing rule files delivered "
                                       "mail",
                 "n/a", "the key account's filing rule files delivered mail", "n/a")

    def mdn_inaccessible_source(self, deliver, plain_id, plain, key_id, key):
        """An ordinary caller's MDN/send whose source is a message only its key co-recipient
        holds: the design's `notSent[creationId]` `notFound` "Email not found.", and no
        follow-up keyword change, no receipt queued. An Email id is the thread and document
        id within its account (`Id::from_parts`), so a fresh ordinary account can hold the
        same id as its key co-recipient; `deliver(subject)` adds a message to the key account
        alone, until one's id is one the ordinary account does not hold."""
        token, source, collided = uuid.uuid4().hex[:12], None, 0
        for number in range(MDN_SOURCE_TRIES):
            deliver(f"Matrix key-only {token} {number}")
            name, listed = self.jmap_call("Email/get", key_id, key, (CORE, MAIL), ids=None,
                                          properties=["subject", "keywords"])
            expect(name == "Email/get", "the key co-recipient's Email/get was refused")
            found = [email for email in listed.get("list") or []
                     if str(email.get("subject")).startswith(f"Matrix key-only {token} ")]
            expect(len(found) == number + 1, f"the key co-recipient holds {len(found)} of "
                   f"{number + 1} key-only messages")
            ids = [email["id"] for email in found]
            name, view = self.jmap_call("Email/get", plain_id, plain, (CORE, MAIL), ids=ids,
                                        properties=["id"])
            expect(name == "Email/get", "the ordinary account's Email/get was refused")
            absent = [number for number in ids if number in (view.get("notFound") or [])]
            collided = len(ids) - len(absent)
            if absent:
                source = absent[0]
                keywords = next(email.get("keywords") or {} for email in found
                                if email["id"] == source)
                break
        expect(source is not None, f"precondition: each of {MDN_SOURCE_TRIES} key-only "
               "message ids names a message of the ordinary account")
        state = view.get("state")
        name, identities = self.jmap_call("Identity/get", plain_id, plain,
                                          (CORE, MAIL, SUBMISSION), ids=None)
        expect(name == "Identity/get", "the ordinary account's Identity/get was refused")
        own = [identity["id"] for identity in identities.get("list") or []
               if identity.get("email") == plain[0]]
        if not own:
            name, created = self.jmap_call("Identity/set", plain_id, plain,
                                           (CORE, MAIL, SUBMISSION),
                                           create={"i1": {"email": plain[0], "name": "Matrix"}})
            own = [((created.get("created") or {}).get("i1") or {}).get("id")]
            expect(name == "Identity/set" and own[0], "the ordinary identity was not created")
        queued = sorted(self.server.jmap("x:QueuedMessage/query", {}).get("ids") or [])
        answers = self.jmap_calls(plain, (CORE, MAIL, MDN), [("MDN/send", {
            "accountId": plain_id, "identityId": own[0], "send": {"k1": {
                "forEmailId": source, "subject": "Matrix receipt",
                "disposition": {"actionMode": "manual-action",
                                "sendingMode": "mdn-sent-manually", "type": "displayed"}}},
            "onSuccessUpdateEmail": {"#k1": {"keywords/$mdnsent": True}}}, "mdn-send")])
        name, reply, _ = answers[0]
        failure = (reply.get("notSent") or {}).get("k1") or {}
        expect_refused((name, failure.get("type"), failure.get("description")),
                       ("MDN/send", "notFound", "Email not found."),
                       "MDN/send for an inaccessible source")
        expect(not reply.get("sent"), "MDN/send for an inaccessible source sent a receipt")
        for other, arguments, _ in answers[1:]:
            expect(other == "Email/set" and not arguments.get("updated"),
                   f"MDN/send's follow-up answered {other} with an update")
        time.sleep(2)
        name, after = self.jmap_call("Email/get", key_id, key, (CORE, MAIL), ids=[source],
                                     properties=["keywords"])
        expect(name == "Email/get" and len(after.get("list") or []) == 1
               and (after["list"][0].get("keywords") or {}) == keywords,
               "the key co-recipient's keywords changed after the refused send")
        name, view = self.jmap_call("Email/get", plain_id, plain, (CORE, MAIL), ids=[],
                                    properties=["id"])
        expect(name == "Email/get" and view.get("state") == state,
               "the ordinary account's Email state changed after the refused send")
        expect(sorted(self.server.jmap("x:QueuedMessage/query", {}).get("ids") or []) == queued,
               "the queue changed after the refused send")
        self.log(f"matrix: MDN/send for an inaccessible source (a key-only message; "
                 f"{collided} key-only id(s) also named an ordinary message first): notSent "
                 "notFound \"Email not found.\"; no follow-up update, keywords, Email state "
                 "and queue unchanged")

    # Mixed-object requests.

    def masked_rows(self, target):
        name, reply = self.jmap_call("x:MaskedEmail/get", target, self.server.admin,
                                     (CORE, REGISTRY))
        rows = reply.get("list") if name == "x:MaskedEmail/get" else None
        expect(isinstance(rows, list), "x:MaskedEmail/get did not answer a list")
        return sorted(row.get("id") for row in rows)

    def mixed_objects(self):
        """One request whose calls name an ordinary and a key account, made directly with
        `using` and without reading the session's capabilities (the design's mixed-object
        and direct requests): the ordinary object is served, the key account's is refused
        with the design's set error, each answer under its own call id."""
        plain_id, _ = self.account("mixed-plain")
        key_id, key = self.enrolled("mixed-key")
        admin = self.server.admin
        before = {target: self.masked_rows(target) for target in (plain_id, key_id)}
        answers = self.jmap_calls(admin, (CORE, REGISTRY), [
            ("x:MaskedEmail/set", {"accountId": plain_id, "create": {"m1": {"enable": True}}},
             "mixed-ordinary"),
            ("x:MaskedEmail/set", {"accountId": key_id, "create": {"m2": {"enable": True}}},
             "mixed-key")])
        expect(len(answers) == 2, "the mixed MaskedEmail request did not answer two calls")
        (ordinary_name, ordinary, _), (key_name, refused, _) = answers
        created = ((ordinary.get("created") or {}).get("m1") or {}).get("id")
        expect_served((ordinary_name, bool(created)), ("x:MaskedEmail/set", True),
                      "mixed request: the ordinary account's MaskedEmail create")
        failure = (refused.get("notCreated") or {}).get("m2") or {}
        expect_refused((key_name, failure.get("type"), "m2" in (refused.get("created") or {})),
                       ("x:MaskedEmail/set", "forbidden", False),
                       "mixed request: the key account's MaskedEmail create")
        expect(self.masked_rows(plain_id) == sorted(before[plain_id] + [created]),
               "mixed request: the ordinary masked address did not read back")
        expect_unchanged(before[key_id], self.masked_rows(key_id),
                         "mixed request: the key account's MaskedEmail rows")
        name, destroyed = self.jmap_call("x:MaskedEmail/set", plain_id, admin, (CORE, REGISTRY),
                                         destroy=[created])
        expect(name == "x:MaskedEmail/set" and created in (destroyed.get("destroyed") or []),
               "mixed request: the ordinary masked address was not removed")

        hours_before = self.settings(key_id, admin)
        answers = self.jmap_calls(key, (CORE, REGISTRY), [
            ("x:CalendarSettings/set", {"accountId": key_id, "update": {
                "singleton": {"workingHours": PRIVATE_HOURS}}}, "mixed-change"),
            ("x:CalendarSettings/set", {"accountId": key_id, "update": {
                "singleton": {"workingHours": hours_before}}}, "mixed-no-op")])
        for (name, reply, call_id) in answers:
            failure = (reply.get("notUpdated") or {}).get("singleton") or {}
            expect_refused((name, failure.get("type"), failure.get("description"),
                            "singleton" in (reply.get("updated") or {})),
                           ("x:CalendarSettings/set", "forbidden", HOURS_REFUSAL, False),
                           f"key owner's x:CalendarSettings/set ({call_id})")
        expect_unchanged(hours_before, self.settings(key_id, admin),
                         "key owner's x:CalendarSettings/set")
        answers = self.jmap_calls(admin, (CORE, REGISTRY), [
            ("x:CalendarSettings/set", {"accountId": plain_id, "update": {
                "singleton": {"workingHours": PRIVATE_HOURS}}}, "mixed-ordinary"),
            ("x:CalendarSettings/set", {"accountId": key_id, "update": {
                "singleton": {"workingHours": hours_before}}}, "mixed-key")])
        expect(len(answers) == 2, "the mixed CalendarSettings request did not answer two calls")
        (name, ordinary, _), (key_name, refused, _) = answers
        expect_served((name, "singleton" in (ordinary.get("updated") or {})),
                      ("x:CalendarSettings/set", True),
                      "mixed request: the ordinary account's working hours")
        failure = (refused.get("notUpdated") or {}).get("singleton") or {}
        expect_refused((key_name, failure.get("type"),
                        "singleton" in (refused.get("updated") or {})),
                       ("x:CalendarSettings/set", "forbidden", False),
                       "mixed request: the key account's no-op working hours")
        expect("Lisbon" in json.dumps(self.settings(plain_id, admin)),
               "mixed request: the ordinary hours did not read back")
        expect_unchanged(hours_before, self.settings(key_id, admin),
                         "mixed request: the key account's working hours")
        self.log("matrix: mixed-object requests: the ordinary MaskedEmail create and working "
                 "hours served, the key account's create notCreated forbidden and its change "
                 "and no-op notUpdated forbidden, each under its own call id")
        self.row("mixed-object requests (direct, without reading capabilities)",
                 "in the same request, the ordinary account's MaskedEmail create and working "
                 "hours update served and read back",
                 "n/a (pending refusals above)",
                 "x:MaskedEmail/set notCreated forbidden; x:CalendarSettings/set notUpdated "
                 "forbidden for a change and a no-op (the owner's with the policy "
                 "description), each answer under its own call id",
                 "the key account's MaskedEmail rows and working hours unchanged")

    # Markers for the lane's leak scans.

    def markers(self):
        _, key = self.enrolled("markers-key")
        _, plain = self.account("markers-plain")
        for auth, kind, label in ((key, "private", "matrix-private"),
                                  (plain, "control", "matrix-control")):
            marker = self.plant(f"{label}-mail", kind)
            message = (f"From: {auth[0]}\r\nTo: {auth[0]}\r\nSubject: {marker}\r\n"
                       f"Message-ID: <{uuid.uuid4().hex}@{DOMAIN}>\r\n\r\n{marker}\r\n")
            session = MailSession("imap", self.ports["imap"], auth[0], auth[1], auth[0],
                                  f"{label} APPEND")
            try:
                session.conn.send(f"a2 APPEND INBOX {{{len(message.encode())}}}\r\n")
                session.conn.until(["+"], f"{label} APPEND")
                session.conn.send(message + "\r\n")
                answer = session.conn.until(["a2 "], f"{label} APPEND")
                expect(answer.startswith("a2 OK"), f"{label}: APPEND was refused")
            finally:
                session.close()
            marker = self.plant(f"{label}-event", kind)
            uid = uuid.uuid4().hex
            status, _ = self.dav(f"/dav/cal/{quote(auth[0])}/default/{uid}.ics", auth, "PUT",
                                 busy_event(uid, 5, marker), {"Content-Type": "text/calendar"})
            expect(status == 201, f"{label}: the event PUT answered HTTP {status}")
        self.log("matrix: planted a private and a control marker in mail and in an event")


def render(rows):
    """The matrix as a Markdown table (labels only)."""
    lines = ["| Case | Positive control | Pending | Enrolled | Side effects | Evidence |",
             "| --- | --- | --- | --- | --- | --- |"]
    for row in rows:
        cells = [row[key].replace("|", "/") for key in
                 ("case", "control", "pending", "enrolled", "effects", "evidence")]
        lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines) + "\n"
