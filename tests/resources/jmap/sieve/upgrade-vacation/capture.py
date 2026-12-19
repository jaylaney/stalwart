#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Stalwart contributors
# SPDX-License-Identifier: AGPL-3.0-only
"""Capture the released vacation writer's scripts (the 1.2.3 upgrade, Task 7).

Runs the released fork binary (0.4.0-beta.1, source adb417777) on a fresh RocksDB store in
RUN_DIR, on ports that the test suite does not use, creates one synthetic account, submits
each case with VacationResponse/set, reads the nonzero `vacation` script with
SieveScript/get and downloads its source blob verbatim. Writes `<case>.sieve`,
`cases.json` and `SHA256SUMS` into OUT_DIR, then stops the server by its exact pid.

Usage: capture.py OLD_BIN RUN_DIR OUT_DIR
"""

import base64
import hashlib
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request

RECOVERY_PORT = 18480
HTTP_PORT = 18481
ADMIN = ("admin", "golden-capture-admin")
USER = ("vacation-golden", "golden-capture-user")
USING = ["urn:ietf:params:jmap:core", "urn:stalwart:jmap"]
MAIL_USING = [
    "urn:ietf:params:jmap:core",
    "urn:ietf:params:jmap:mail",
    "urn:ietf:params:jmap:vacationresponse",
    "urn:ietf:params:jmap:sieve",
]

# Each case is the full set of five fields plus isEnabled, applied in this order to one
# account: the writer keeps one `vacation` script and rewrites it per case. "default" sets
# isEnabled alone on a fresh account (the writer's default settings, built from scratch);
# "disabled" changes isEnabled alone (the writer keeps the previous blob).
CASES = [
    ("default", {"isEnabled": True}),
    (
        "dates",
        {
            "isEnabled": True,
            "fromDate": "2026-12-20T09:30:00Z",
            "toDate": "2027-01-04T18:00:00Z",
            "subject": "Out of office",
            "textBody": "I am away until January.\nBack on the 4th.",
            "htmlBody": None,
        },
    ),
    (
        "subject-escaped",
        {
            "isEnabled": True,
            "fromDate": None,
            "toDate": None,
            "subject": 'Away "for now" \\ back soon',
            "textBody": "Plain body.",
            "htmlBody": None,
        },
    ),
    (
        "text-only",
        {
            "isEnabled": True,
            "fromDate": None,
            "toDate": None,
            "subject": None,
            "textBody": 'Quotes "here", a backslash \\ there, café ☃ and\r\na CRLF line.',
            "htmlBody": None,
        },
    ),
    (
        "html-only",
        {
            "isEnabled": True,
            "fromDate": None,
            "toDate": None,
            "subject": "Away",
            "textBody": None,
            "htmlBody": '<div>Away</div><div>until "Monday" \\ back</div>'
            '<p>See <a href="https://example.com/x">the page</a> &amp; more</p>'
            "<table><tr><td>a</td><td>b</td></tr></table>",
        },
    ),
    (
        "multipart",
        {
            "isEnabled": True,
            "fromDate": "2026-12-24T00:00:00Z",
            "toDate": None,
            "subject": "Holidays",
            "textBody": "Away for the holidays.",
            "htmlBody": "<p>Away for the <b>holidays</b>.</p>",
        },
    ),
    (
        "absent-bodies",
        {
            "isEnabled": True,
            "fromDate": None,
            "toDate": "2027-02-01T00:00:00Z",
            "subject": "Subject only",
            "textBody": None,
            "htmlBody": None,
        },
    ),
    (
        "subject-linebreak",
        {
            "isEnabled": True,
            "fromDate": None,
            "toDate": None,
            "subject": "Line one\r\nline two",
            "textBody": "Body.",
            "htmlBody": None,
        },
    ),
    ("disabled", {"isEnabled": False}),
]


def basic(creds):
    return "Basic " + base64.b64encode(f"{creds[0]}:{creds[1]}".encode()).decode()


def request(url, creds, body=None, raw=False):
    headers = {"Authorization": basic(creds)}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers)
    with urllib.request.urlopen(req, timeout=30) as resp:
        payload = resp.read()
    return payload if raw else json.loads(payload)


def wait_for(url, creds, proc, seconds=120):
    deadline = time.time() + seconds
    while time.time() < deadline:
        if proc.poll() is not None:
            raise SystemExit(f"server exited with {proc.returncode}")
        try:
            return request(url, creds)
        except (urllib.error.URLError, ConnectionError, OSError):
            time.sleep(0.5)
    raise SystemExit(f"server not ready at {url}")


def stop(proc):
    print(f"stopping pid {proc.pid}")
    os.kill(proc.pid, 15)
    try:
        proc.wait(timeout=60)
    except subprocess.TimeoutExpired:
        os.kill(proc.pid, 9)
        proc.wait()


def first_response(resp):
    return resp["methodResponses"][0][1]


def main():
    old_bin, run_dir, out_dir = sys.argv[1:4]
    os.makedirs(run_dir, exist_ok=False)
    run_dir = os.path.abspath(run_dir)
    datastore = os.path.join(run_dir, "datastore.json")
    with open(datastore, "w") as f:
        json.dump({"@type": "RocksDb", "path": os.path.join(run_dir, "rocks.db")}, f)
    cert = os.path.join(run_dir, "cert.pem")
    key = os.path.join(run_dir, "key.pem")
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256", "-days", "30",
         "-subj", "/CN=mail.example.com", "-addext", "subjectAltName=DNS:mail.example.com",
         "-keyout", key, "-out", cert],
        check=True, capture_output=True,
    )
    env = dict(os.environ)
    env["STALWART_RECOVERY_ADMIN"] = f"{ADMIN[0]}:{ADMIN[1]}"
    # The debug build's request handlers overflow the default 2 MiB worker stack.
    env["RUST_MIN_STACK"] = "16777216"
    log = open(os.path.join(run_dir, "server.log"), "ab")

    # Phase 1: recovery mode, provisioning through the registry as the fallback admin.
    renv = dict(env, STALWART_RECOVERY_MODE="1", STALWART_RECOVERY_MODE_PORT=str(RECOVERY_PORT))
    proc = subprocess.Popen([old_bin, "--config", datastore], cwd=run_dir, env=renv,
                            stdout=log, stderr=log)
    print(f"recovery server pid {proc.pid}")
    rbase = f"http://127.0.0.1:{RECOVERY_PORT}"
    session = wait_for(f"{rbase}/jmap/session", ADMIN, proc)
    acc = next(iter(session["accounts"]))

    def create(obj_type, obj):
        resp = request(f"{rbase}/jmap", ADMIN, {
            "using": USING,
            "methodCalls": [[f"x:{obj_type}/set", {"accountId": acc, "create": {"i0": obj}}, "0"]],
        })
        r = first_response(resp)
        if "i0" not in (r.get("created") or {}):
            raise SystemExit(f"{obj_type} not created: {json.dumps(r)}")
        return r["created"]["i0"]["id"]

    create("NetworkListener", {"name": "http", "bind": {f"127.0.0.1:{HTTP_PORT}": True},
                               "protocol": "http", "useTls": False, "implicitTls": False})
    domain_id = create("Domain", {"name": "example.com", "enable": True})
    cert_id = create("Certificate", {"certificate": {"@type": "File", "filePath": cert},
                                     "privateKey": {"@type": "File", "filePath": key}})
    r = first_response(request(f"{rbase}/jmap", ADMIN, {
        "using": USING,
        "methodCalls": [["x:SystemSettings/set", {"accountId": acc, "update": {"singleton": {
            "defaultCertificateId": cert_id, "defaultDomainId": domain_id,
            "defaultHostname": "mail.example.com"}}}, "0"]],
    }))
    if "singleton" not in (r.get("updated") or {}):
        raise SystemExit(f"settings not updated: {json.dumps(r)}")
    create("Account", {"@type": "User", "name": USER[0], "domainId": domain_id,
                       "credentials": {"0": {"@type": "Password", "secret": USER[1]}}})
    stop(proc)

    # Phase 2: normal mode, the cases as the synthetic account.
    proc = subprocess.Popen([old_bin, "--config", datastore], cwd=run_dir, env=env,
                            stdout=log, stderr=log)
    print(f"server pid {proc.pid}")
    base = f"http://127.0.0.1:{HTTP_PORT}"
    user = (f"{USER[0]}@example.com", USER[1])
    try:
        session = wait_for(f"{base}/jmap/session", user, proc)
        uacc = session["primaryAccounts"]["urn:ietf:params:jmap:mail"]
        # The template names the default hostname over TLS; keep its path only.
        download = base + "/" + session["downloadUrl"].split("/", 3)[3]
        cases = []
        sums = []
        for name, fields in CASES:
            resp = request(f"{base}/jmap", user, {
                "using": MAIL_USING,
                "methodCalls": [
                    ["VacationResponse/set",
                     {"accountId": uacc, "update": {"singleton": fields}}, "0"],
                    ["VacationResponse/get", {"accountId": uacc, "ids": None}, "1"],
                    ["SieveScript/query", {"accountId": uacc}, "2"],
                    ["SieveScript/get", {"accountId": uacc, "ids": None}, "3"],
                ],
            })
            responses = resp["methodResponses"]
            set_r = responses[0][1]
            if "singleton" not in (set_r.get("updated") or {}):
                raise SystemExit(f"case {name}: not updated: {json.dumps(set_r)}")
            vacation = responses[1][1]["list"][0]
            scripts = [s for s in responses[3][1]["list"] if s["name"] == "vacation"]
            if len(scripts) != 1:
                raise SystemExit(f"case {name}: scripts {json.dumps(responses[3][1])}")
            script = scripts[0]
            url = (download.replace("{accountId}", uacc).replace("{blobId}", script["blobId"])
                   .replace("{name}", "vacation.sieve").replace("{type}", "application/sieve"))
            blob = request(url, user, raw=True)
            path = os.path.join(out_dir, f"{name}.sieve")
            with open(path, "wb") as f:
                f.write(blob)
            digest = hashlib.sha256(blob).hexdigest()
            sums.append(f"{digest}  {name}.sieve")
            cases.append({
                "case": name,
                "input": fields,
                "vacationResponse": vacation,
                "script": {"id": script["id"], "name": script["name"],
                           "isActive": script["isActive"], "blobId": script["blobId"],
                           "size": len(blob), "sha256": digest},
            })
            print(f"case {name}: {len(blob)} bytes, active {script['isActive']}")
    finally:
        stop(proc)
    with open(os.path.join(out_dir, "cases.json"), "w") as f:
        json.dump({"writer": os.path.basename(old_bin), "cases": cases}, f, indent=2,
                  ensure_ascii=False)
        f.write("\n")
    with open(os.path.join(out_dir, "SHA256SUMS"), "w") as f:
        f.write("\n".join(sums) + "\n")


if __name__ == "__main__":
    main()
