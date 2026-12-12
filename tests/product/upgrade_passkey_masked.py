# SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
"""Exercise passkeys and masked addresses with the shipping binary on a disposable store."""

from __future__ import annotations

import argparse
import base64
from email.message import EmailMessage
import hashlib
import http.client
import json
import os
from pathlib import Path
import secrets
import smtplib
import subprocess
import sys
import tempfile
import time
from urllib.parse import parse_qs, urlencode, urlsplit

from fresh_store import FreshServer, GateError, expect, single, tls_context
import runner

PUBLIC_ORIGIN = "https://localhost"
RP_ID = "localhost"
DOMAIN = "upgrade-passkey-masked.test"
CORE = "urn:ietf:params:jmap:core"
REGISTRY = "urn:stalwart:jmap"
MAIL = "urn:ietf:params:jmap:mail"
SCOPE = "urn:ietf:params:oauth:scope:mail offline_access"
CLIENT_ID = "upgrade-passkey-masked-control"
REDIRECT = "https://client.example.test/callback"
DEVICE_GRANT = "urn:ietf:params:oauth:grant-type:device_code"
ORDINARY, PENDING, ENROLLED, RECIPIENT = "ordinary", "pending", "enrolled", "recipient"


class Controls:
    def __init__(self, server, passkey_client):
        self.server = server
        self.passkey_client = Path(passkey_client).resolve()
        expect(self.passkey_client.is_file() and os.access(self.passkey_client, os.X_OK),
               "passkey client is missing or lacks execute permission")
        self.base = urlsplit(server.url)
        expect(self.base.scheme == "http" and self.base.hostname == "127.0.0.1"
               and self.base.port and self.base.netloc == f"127.0.0.1:{self.base.port}"
               and not (self.base.path or self.base.query or self.base.fragment),
               "the fixture HTTP transport must be a loopback listener")
        expect(server.public_origin == PUBLIC_ORIGIN, "the fixture public origin differs")
        self.passed = []
        self.users = {}
        self.pending_token = None

    def http(self, path, *, body=None, form=None, auth=None, bearer=None,
             raw=None, method=None, headers=None):
        headers = dict(headers or {})
        if auth:
            headers["Authorization"] = "Basic " + base64.b64encode(
                ":".join(auth).encode()).decode()
        if bearer:
            headers["Authorization"] = "Bearer " + bearer
        if body is not None:
            headers["Content-Type"] = "application/json"
            raw = json.dumps(body).encode()
        if form is not None:
            headers["Content-Type"] = "application/x-www-form-urlencoded"
            raw = urlencode(form).encode()
        client = http.client.HTTPConnection("127.0.0.1", self.base.port, timeout=15)
        try:
            client.request(method or ("GET" if raw is None else "POST"), path, raw, headers)
            response = client.getresponse()
            return response.status, response.read()
        except (OSError, http.client.HTTPException) as error:
            raise GateError(f"{path}: HTTP transport failed ({type(error).__name__})") from None
        finally:
            client.close()

    def json(self, path, *, status=200, **request):
        observed, raw = self.http(path, **request)
        expect(observed == status, f"{path}: expected HTTP {status}, got {observed}")
        try:
            result = json.loads(raw)
        except (ValueError, UnicodeError):
            raise GateError(f"{path}: invalid JSON response") from None
        expect(isinstance(result, dict), f"{path}: expected a JSON object")
        return result

    def jmap(self, method, target, *, auth=None, bearer=None, error=None, **args):
        result = self.json("/jmap/", auth=auth, bearer=bearer, body={
            "using": [CORE, MAIL if not method.startswith("x:") else REGISTRY],
            "methodCalls": [[method, {"accountId": target, **args}, "0"]],
        })
        replies = result.get("methodResponses")
        expect(isinstance(replies, list) and len(replies) == 1 and isinstance(replies[0], list)
               and len(replies[0]) == 3 and replies[0][2] == "0"
               and isinstance(replies[0][1], dict), f"{method}: unexpected JMAP envelope")
        name, reply, _ = replies[0]
        expect(name == ("error" if error else method)
               and (not error or reply.get("type") == error),
               f"{method}: unexpected JMAP method result (expected {error or 'success'}, got "
               f"{name if name == 'error' else 'success'} {reply.get('type')!r})")
        return reply

    def helper(self, op, field, **args):
        try:
            result = subprocess.run(
                [str(self.passkey_client)], input=json.dumps({"op": op, **args}).encode(),
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True, timeout=15,
            )
            response = json.loads(result.stdout)
        except (ValueError, OSError, subprocess.SubprocessError) as error:
            raise GateError(f"passkey helper {op} failed ({type(error).__name__})") from None
        value = response.get(field) if isinstance(response, dict) else None
        expect(isinstance(value, dict) and value, f"passkey helper {op} omitted {field}")
        return value

    def seed(self):
        domain_id = self.server.domain(DOMAIN)
        admin = self.server.admin
        for name in (ORDINARY, PENDING, ENROLLED, RECIPIENT):
            ordinary = name in (ORDINARY, RECIPIENT)
            username, password = f"{name}@{DOMAIN}", secrets.token_urlsafe(32)
            self.server.redactor.credentials(username, password)
            account_id = self.server.create("Account", {
                "@type": "User", "name": name, "domainId": domain_id,
                "credentials": {"0": {"@type": "Password", "secret": password}} if ordinary else {},
            })
            self.users[name] = (account_id, (username, password))
            if not ordinary:
                issued = self.json("/api/vault/setup-token", auth=admin, body={"account": username})
                token = runner.response_string(issued, "token", "setup-token")
                self.server.redactor.secret(token)
                if name == ENROLLED:
                    self.redeem((username, password), token)
                else:
                    self.pending_token = token
        self.server.create("OAuthClient", {
            "clientId": CLIENT_ID, "redirectUris": {REDIRECT: True}, "scopes": {"mail": True},
            "grantTypes": {"authorizationCode": True, "deviceCode": True, "refreshToken": True},
        })
        self.passed.append("public issuance of pending and enrolled fixtures")

    def redeem(self, auth, token):
        reply = self.json("/api/vault/setup", body={
            "username": auth[0], "token": token, "password": auth[1],
        })
        self.server.redactor.secret(runner.response_string(reply, "recovery_key", "setup"))

    def register(self, target, auth):
        reply = self.jmap("x:Passkey/registrationOptions", target, auth=auth,
                          currentSecret=auth[1])
        public_key = reply.get("publicKey", {})
        expect(public_key.get("rp", {}).get("id") == RP_ID, "registration RP ID differs")
        user_handle = runner.response_string(public_key.get("user"), "id", "registration options")
        challenge = runner.response_string(public_key, "challenge", "registration options")
        credential = self.helper("new", "credential")
        registration = self.helper("register", "registration", credential=credential,
                                   challenge=challenge, rpId=RP_ID, origin=PUBLIC_ORIGIN)
        reply = self.jmap("x:Passkey/set", target, auth=auth, create={
            "fixture": {"description": "Upgrade passkey fixture", "registration": registration},
        })
        created = runner.response_string((reply.get("created") or {}).get("fixture"),
                                         "id", "owner passkey creation")
        return created, credential, user_handle

    def assertion(self, credential, user_handle):
        options = self.json("/api/auth", body={"type": "passkeyOptions"})
        expect(options.get("type") == "passkeyOptions" and options.get("rpId") == RP_ID,
               "sign-in did not return passkey options for the fixture RP ID")
        challenge = runner.response_string(options, "challenge", "sign-in options")
        return self.helper("assert", "assertion", credential=credential, challenge=challenge,
                           rpId=RP_ID, origin=PUBLIC_ORIGIN, userHandle=user_handle)

    def token(self, grant_type, *, status=200, **form):
        reply = self.json("/auth/token", status=status, form={
            "grant_type": grant_type, "client_id": CLIENT_ID, **form,
        })
        if status == 200:
            for field in ("access_token", "refresh_token"):
                self.server.redactor.secret(runner.response_string(reply, field, "OAuth token"))
        return reply

    def browser_grant(self, auth, *, credential=None, user_handle=None):
        verifier, state = secrets.token_urlsafe(48), secrets.token_urlsafe(24)
        challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
        query = urlencode({
            "response_type": "code", "client_id": CLIENT_ID, "redirect_uri": REDIRECT,
            "scope": SCOPE, "code_challenge": challenge.decode().rstrip("="),
            "code_challenge_method": "S256", "state": state,
        })
        if credential is None:
            fields = {"type": "authCode", "accountName": auth[0], "accountSecret": auth[1]}
        else:
            fields = {"type": "authCodePasskey",
                      "credential": self.assertion(credential, user_handle)}
        response = self.json("/api/auth", body={**fields, "query": query, "consent": True})
        expect(response.get("type") == "authenticated", "browser OAuth sign-in was unsuccessful")
        location = urlsplit(runner.response_string(response, "location", "browser sign-in"))
        params = parse_qs(location.query)
        expect(location._replace(query="").geturl() == REDIRECT and params.get("state") == [state]
               and len(params.get("code", [])) == 1, "browser OAuth redirect differs")
        code = params["code"][0]
        self.server.redactor.secret(code)
        return self.token("authorization_code", redirect_uri=REDIRECT,
                          code=code, code_verifier=verifier)

    def device_grant(self, credential, user_handle):
        codes = self.json("/auth/device", form={"client_id": CLIENT_ID, "scope": SCOPE})
        device_code = runner.response_string(codes, "device_code", "device authorization")
        user_code = runner.response_string(codes, "user_code", "device authorization")
        self.server.redactor.secret(device_code)
        self.server.redactor.secret(user_code)
        approval = self.json("/api/auth", body={
            "type": "authDevicePasskey", "code": user_code, "consent": True,
            "credential": self.assertion(credential, user_handle),
        })
        expect(approval == {"type": "verified"}, "device OAuth sign-in was unsuccessful")
        return self.token(DEVICE_GRANT, device_code=device_code)

    def check_access(self, target, grant):
        reply = self.jmap("Mailbox/get", target, bearer=grant["access_token"], ids=[])
        expect(reply.get("accountId") == target and reply.get("list") == [],
               "OAuth access token did not open the ordinary fixture mailbox account")

    def get_rows(self, kind, target, auth):
        reply = self.jmap(f"x:{kind}/get", target, auth=auth)
        rows = reply.get("list")
        expect(isinstance(rows, list) and all(isinstance(row, dict) for row in rows),
               f"x:{kind}/get: invalid object list")
        return rows

    def check_set_error(self, response, field, key, expected, method, properties=None):
        failure = (response.get(field) or {}).get(key) or {}
        expect(failure.get("type") == expected
               and (properties is None or failure.get("properties") == properties),
               f"{method}: expected {field} with {expected}")
        success = {"notCreated": "created", "notUpdated": "updated"}[field]
        expect(key not in (response.get(success) or {}), f"{method}: denied operation changed state")

    def mask(self, target, auth, **fields):
        reply = self.jmap("x:MaskedEmail/set", target, auth=auth, create={"fixture": fields})
        item = (reply.get("created") or {}).get("fixture")
        return (runner.response_string(item, "id", "masked creation"),
                runner.response_string(item, "email", "masked creation"))

    def setup_conflict(self, auth, expected):
        reply = self.json("/api/vault/setup-token", status=409, auth=self.server.admin,
                          body={"account": auth[0]})
        expect(reply == {"error": expected}, f"setup-token: expected {expected}")

    def remove_passkey(self, target, auth, key_id):
        result = self.jmap("x:Passkey/set", target, auth=auth, destroy=[key_id])
        expect(result.get("destroyed") == [key_id], "passkey removal was not confirmed")
        expect(self.get_rows("Passkey", target, auth) == [], "a removed passkey remained visible")

    def passkeys(self):
        target, auth = self.users[ORDINARY]
        admin = self.server.admin
        key_id, credential, user_handle = self.register(target, auth)
        expect([row.get("id") for row in self.get_rows("Passkey", target, auth)] == [key_id],
               "the owner's registered passkey did not read back")
        password = self.browser_grant(auth)
        passkey = self.browser_grant(auth, credential=credential, user_handle=user_handle)
        device = self.device_grant(credential, user_handle)
        self.check_access(target, device)
        grants = []
        for grant in (password, passkey):
            renewed = self.token("refresh_token", refresh_token=grant["refresh_token"])
            self.check_access(target, renewed)
            grants.append(renewed)
        self.passed.append("owner registration, browser and device sign-in, use and refresh")

        mask_id, _ = self.mask(target, auth, enable=False)
        self.setup_conflict(auth, "account already has credentials")
        updated = self.jmap("x:Passkey/set", target, auth=admin,
                            update={key_id: {"description": "Admin-edited fixture"}})
        expect(key_id in (updated.get("updated") or {})
               and any(row.get("id") == key_id and row.get("description") == "Admin-edited fixture"
                       for row in self.get_rows("Passkey", target, auth)),
               "an authorized admin passkey description edit did not read back")
        # Warm the access token cache after the description edit.
        for grant in grants:
            self.check_access(target, grant)
        self.remove_passkey(target, auth, key_id)
        for grant in grants:
            reply = self.token("refresh_token", status=400, refresh_token=grant["refresh_token"])
            expect(reply == {"error": "invalid_grant"}, "a revoked OAuth grant could still refresh")
        self.setup_conflict(auth, "account already holds masked addresses")
        destroyed = self.jmap("x:MaskedEmail/set", target, auth=auth, destroy=[mask_id])
        expect(destroyed.get("destroyed") == [mask_id], "ordinary masked removal was not confirmed")
        key_id, _, _ = self.register(target, auth)
        self.remove_passkey(target, admin, key_id)
        self.passed.append("admin description edit and removal, owner removal and grant revocation")
        self.passed.append("setup-token refusal precedence for passkey and masked address")

    def refusals(self):
        admin = self.server.admin
        for name in (ORDINARY, PENDING, ENROLLED):
            target, auth = self.users[name]
            # A direct administrative write expresses the credential type that is prohibited
            # here. It carries no key or registration assertion.
            result = self.jmap("x:Account/set", self.server.account_id, auth=admin, update={
                target: {"credentials/99": {"@type": "Passkey", "description": "Unsupported"}},
            })
            self.check_set_error(result, "notUpdated", target, "invalidProperties",
                                 "x:Account/set", ["credentials"])
            if name == ORDINARY:
                continue
            request_auth = admin if name == PENDING else auth
            options_error = self.jmap("x:Passkey/registrationOptions", target, auth=request_auth,
                                      currentSecret="unused-test-value", error="forbidden")
            expect(options_error.get("description") ==
                   "Passkey registration is unavailable for zero-access accounts.",
                   "protected registration options did not report the account policy")
            # The verifier parses the attestation before checking protection. Use a
            # throwaway key and a challenge that was never issued for any account.
            registration = self.helper("register", "registration",
                                       credential=self.helper("new", "credential"),
                                       challenge=secrets.token_urlsafe(32),
                                       rpId=RP_ID, origin=PUBLIC_ORIGIN)
            result = self.jmap("x:Passkey/set", target, auth=request_auth,
                               create={"fixture": {"description": "Protected fixture",
                                                   "registration": registration}})
            self.check_set_error(result, "notCreated", "fixture", "forbidden", "x:Passkey/set")
            result = self.jmap("x:MaskedEmail/set", target, auth=request_auth,
                               create={"fixture": {"enable": True}})
            self.check_set_error(result, "notCreated", "fixture", "forbidden", "x:MaskedEmail/set")
            for kind in ("Passkey", "MaskedEmail"):
                expect(self.get_rows(kind, target, request_auth) == [],
                       f"a denied {kind} object for the {name} account remained visible")
            caller = "authorized admin" if name == PENDING else "owner"
            self.passed.append(f"{name} registration and masked creation refusals for {caller}")
        self.passed.append("direct admin credential insertion denied for all account states")
        self.redeem(self.users[PENDING][1], self.pending_token)
        self.pending_token = None
        self.passed.append("pending setup still redeemed after denied writes")

    def deliveries(self):
        _, sender = self.users[ORDINARY]
        target, recipient = self.users[RECIPIENT]
        controls = (
            ("disabled", {"enable": False}),
            ("expired", {"enable": True, "expiresAt": "2000-01-01T00:00:00Z"}),
        )
        for label, fields in controls:
            object_id, address = self.mask(target, recipient, **fields)
            self.smtp_control(sender, address, accepted=False)
            expect(any(row.get("id") == object_id for row in
                       self.get_rows("MaskedEmail", target, recipient)),
                   f"{label} masked address did not persist")
            self.setup_conflict(recipient, "account already holds masked addresses")
            destroyed = self.jmap("x:MaskedEmail/set", target, auth=recipient, destroy=[object_id])
            expect(destroyed.get("destroyed") == [object_id],
                   f"{label} masked control could not be removed")
        _, enabled = self.mask(target, recipient, enable=True)
        self.setup_conflict(recipient, "account already holds masked addresses")
        subject = f"Upgrade masked delivery {secrets.token_hex(12)}"
        self.smtp_control(sender, enabled, accepted=True, subject=subject)
        self.wait_for_mail(target, recipient, lambda row: row.get("subject") == subject,
                           "masked SMTP message did not reach its owner")
        self.passed.append("eligible masked SMTP delivery with expired and disabled refusals")
        return enabled

    def wait_for_mail(self, target, auth, matches, error):
        deadline = time.monotonic() + 30
        while True:
            result = self.jmap("Email/get", target, auth=auth, properties=["subject", "to"])
            count = sum(matches(row) for row in result.get("list", []))
            expect(count < 2, "the fixture got duplicate mail")
            if count:
                return
            expect(time.monotonic() < deadline, error)
            time.sleep(0.25)

    def smtp_control(self, sender, address, *, accepted, subject=None):
        try:
            with smtplib.SMTP_SSL("127.0.0.1", self.server.smtp_port,
                                  context=tls_context(), timeout=15) as connection:
                connection.login(*sender)
                if accepted:
                    message = EmailMessage()
                    message["From"], message["To"], message["Subject"] = sender[0], address, subject
                    message.set_content("A synthetic masked delivery control.")
                    expect(not connection.send_message(message),
                           "the active masked SMTP recipient was rejected")
                else:
                    expect(connection.mail(sender[0])[0] == 250, "SMTP sender was refused")
                    expect(connection.rcpt(address)[0] == 550,
                           "an inactive masked SMTP recipient was not refused")
        except (smtplib.SMTPException, OSError) as error:
            raise GateError(f"SMTP submission failed ({type(error).__name__})") from None

    def calendar(self, masked_address):
        for name in (ORDINARY, ENROLLED):
            _, auth = self.users[name]
            path = f"/dav/cal/{auth[0]}/upgrade-fixture/"
            status, _ = self.http(path, auth=auth, method="MKCALENDAR")
            expect(status == 201, f"{name} calendar operation: MKCALENDAR returned {status}")
            uid = secrets.token_hex(16)
            event_url = path + "event.ics"
            status, _ = self.http(event_url, auth=auth, method="PUT",
                                  headers={"Content-Type": "text/calendar"},
                                  raw=single(uid, "Upgrade calendar control").encode())
            expect(status == 201, f"{name} calendar operation: PUT returned {status}")
            status, body = self.http(event_url, auth=auth)
            expect(status == 200 and f"UID:{uid}".encode() in body,
                   f"{name} calendar operation: could not read written event")
        self.passed.append("ordinary and enrolled CalDAV event write and read")
        subject, uid = f"Upgrade invitation {secrets.token_hex(12)}", secrets.token_hex(16)
        invitation = single(uid, subject).replace("SEQUENCE:0\r\n",
            f"ORGANIZER:mailto:{auth[0]}\r\n"
            f"ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{masked_address}\r\n"
            "SEQUENCE:0\r\n")
        status, _ = self.http(path + "invite.ics", auth=auth, method="PUT",
                              headers={"Content-Type": "text/calendar"}, raw=invitation.encode())
        expect(status == 201, f"masked invitation PUT returned HTTP {status}")
        target, recipient = self.users[RECIPIENT]
        self.wait_for_mail(target, recipient,
                           lambda row: subject in (row.get("subject") or "")
                           and any(entry.get("email") == masked_address
                                   for entry in row.get("to") or []),
                           "the masked invitation did not reach its ordinary recipient")
        self.passed.append("enrolled organizer's invitation fan-out to an eligible masked address")

    def run(self):
        for check in (self.seed, self.passkeys, self.refusals):
            try:
                check()
            except RuntimeError as error:
                raise GateError(f"{check.__name__}: {error}") from None
        self.calendar(self.deliveries())
        return tuple(self.passed)


def run_passkey_masked_controls(server, passkey_client):
    """Run on a candidate lane with fresh fixture names and current default roles.

    The caller owns the running server. Supply a ProductServer-compatible instance with the
    fixture HTTPS public_origin, a plain loopback url, an implicit TLS loopback smtp_port,
    recovery admin credentials, redactor and the existing domain/create provisioning methods.
    The helper executable gets one JSON request per launch through stdin. It emits one reply on
    stdout. This routine returns secret-free check labels and leaves fixture rows in the lane.
    """
    return Controls(server, passkey_client).run()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--passkey-client", required=True, type=Path)
    parser.add_argument("--log-dir", required=True, type=Path, help="new private results directory")
    args = parser.parse_args(argv)
    try:
        logs = runner.log_directory(args.log_dir)
    except (OSError, ValueError) as error:
        print(f"Cannot create the log directory ({type(error).__name__})", file=sys.stderr)
        return 1

    lines, failed = [], True
    try:
        with tempfile.TemporaryDirectory(prefix="stalwart-upgrade-passkey-masked-") as directory:
            server = None
            controls = None
            try:
                for name, executable in (("server", args.binary), ("passkey helper", args.passkey_client)):
                    expect(executable.is_file() and os.access(executable, os.X_OK),
                           f"{name} is missing or lacks execute permission")
                server = FreshServer(args.binary, Path(directory), public_origin=PUBLIC_ORIGIN)
                server.bootstrap()
                controls = Controls(server, args.passkey_client)
                controls.run()
                failed = False
            except RuntimeError as error:
                lines.append(f"FAIL {error}")
            except (OSError, ValueError, KeyError, TypeError, AttributeError,
                    subprocess.SubprocessError) as error:
                lines.append(f"FAIL harness error ({type(error).__name__})")
            finally:
                if server is not None:
                    try:
                        server.close()
                    except (RuntimeError, OSError, ValueError, subprocess.SubprocessError):
                        failed = True
                        lines.append("FAIL stopping the disposable server")
                if controls is not None:
                    lines[:0] = [f"PASS {line}" for line in controls.passed]
        lines.append("Evidence boundary: sequential checks through the public API. "
                     "Protected browser/device submissions, forced commit orders, "
                     "masked iTIP REFRESH and blocked setup redemption are checked separately.")
        runner.retain_log(logs, "upgrade-passkey-masked.log", "\n".join(lines) + "\n")
        for line in lines:
            print(line, flush=True)
    except OSError as error:
        print(f"Cannot retain the results ({type(error).__name__})", file=sys.stderr)
        return 1
    finally:
        os.close(logs)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
