# Zero-access calendar: manual client checklist

**Status for the `0.4.0-beta.1` prerelease (upstream `v1.0.3`): pending; no results
recorded.** The build to test is the published `fork-v0.4.0-beta.1` shipping artifact (the
GitHub prerelease `release-0.4.0-beta-1`), built in the shipping configuration (`cargo build
--release --locked -p stalwart --no-default-features --features rocks`), whose `--version`
reads `Stalwart Server fork v0.4.0-beta.1 (upstream v1.0.3
8b32686532d34623e9ce8e1237cf2bed9554af38; source <full commit>; clean)`; record the exact line
and the binary's checksum with the results. Run it on a fresh store, with accounts set up
afresh. Results recorded against earlier releases (`0.1.x`, `0.2.0-beta.1`, `0.3.0-beta.1`)
are not evidence for this release.

Run once per release against a server built from this branch, with TOTP
enrolled on one of the two accounts used.

Clients: Apple Calendar on macOS and on iOS, Thunderbird, DAVx5.

For each client:
1. Add the account with the primary password (TOTP-enabled account: with an app password instead).
2. Create an event with title, location, notes, URL and a 10-minute alert; confirm it appears after a refresh.
3. Edit the title and move the event to a different calendar.
4. Create a weekly recurring event, then change one occurrence; confirm the exception survives a refresh.
5. Delete an event.
6. Rename a calendar and change its colour; confirm both after a refresh.
7. Set a custom timezone on a calendar (Thunderbird: calendar properties).
8. Copy a calendar (clients that support it) or export and re-import.
9. Go offline, edit two events, come back online; confirm both edits sync.
10. Change the password through the account page, reconnect the client with the new password.
11. Log in with an app password; revoke it through the account page; confirm the client is refused.
12. Enrol TOTP through the account page (the account page is where TOTP is enrolled and removed); confirm the client needs an app password; remove TOTP. A client with a cached session keeps working until its next authentication (spec 5), so reconnect the client before judging the result.
13. Invitations between two key accounts (release 2), with a client connected to each: from the first account, invite the second; confirm the invitation appears in the second client's inbox and on its calendar at its next refresh (no email is sent). Accept it from the second client; confirm the first client shows the attendee as accepted. Move the event from the first client; confirm the second client shows the new time. Delete the event from the first client; confirm the second client shows it cancelled. Repeat the invitation once with an external address alongside the second account; confirm the external address receives the invitation email and the client shows its `SCHEDULE-STATUS` as `1.1` (sent), while the second account gets no email.
14. Reply handling across clients (release 2): with an organizer client and an attendee client connected to two key accounts, invite, let the attendee accept, then move the event from the organizer and let the attendee accept again. The organizer must show the second acceptance. A client that strips SEQUENCE from the attendee's copy would have every reply to a rescheduled event kept as history (the drain's stale-reply check reads an absent SEQUENCE as 0); if the organizer never shows the second acceptance, record the client and its version.
15. Key pinning's refusal (`SCHEDULE-STATUS` 3.8): with clients connected to two key accounts, invite the second account from the first, then give the second account a new key (destroy it, re-create it with the same address and set it up again; only a fresh setup changes a key), and edit the event from the first client. Record how Apple Calendar, Thunderbird and DAVx5 show `3.8` on that attendee (shown as such, shown as a delivery failure, or not shown) and their versions. The account page's contacts screen is where the user compares and confirms the new key.

Server-side, after the run: `STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::za_tests` passes against the same build, and the admin
can read nothing meaningful in the stored records (spot-check with the leak scanner's output).

## Calendar sharing (release 4)

Use two disposable, setup-complete key accounts, an owner and grantee, with app passwords for Apple Calendar. Record OS/client versions and server build. Turn `enableAssistedDiscovery` on for Apple checks. For each observation record what the client shows immediately, then what owner and grantee show after drain and refresh; those are distinct results.

1. Grant `view` using the vault API after confirming the grantee's pin. On Apple Calendar for macOS and iOS, confirm the owner's calendar appears under the grantee account, its events read, and the client treats it as read-only; attempt a write and capture the 403/UI response.
2. Change the grant to `edit`. Edit from each Apple platform and confirm owner and grantee round trips. Change colour/order as grantee: they are shared calendar dead properties, so confirm the owner sees the colour change. Downgrade to `view`, attempt colour change, and record whether Apple keeps a local colour, reverts it, or reports the 403.
3. From the shared calendar, have the grantee invite someone and change/cancel the event. Record whether Apple offers invitees, how the recipient displays the owner's invitation and `SENT-BY` grantee, and the final recipient status. Have the grantee reply from its own invitation copy and, separately, from the shared copy; after drain and refresh, check both copies. Repeat with the grantee as sole attendee declining from the shared copy without `SCHEDULE-FORCE-SEND`; its own copy should end DECLINED. Record immediate UI separately.
4. Add a display alarm to the owner's scheduled event from the edit grantee. Drag an event in both directions between shared and grantee-owned calendars, and between owner shared and unshared calendars. Record the actual requests, response and resulting copies rather than assuming the client sends `MOVE`.
5. Revoke by the grant id listed by `shares`. Confirm the grantee loses it on the next refresh; grant again and confirm it reappears. Rename the owner's calendar and confirm discovery/sync after the boundary. Compare initial sync and incremental sync behavior where the client exposes it.
6. Turn assisted discovery off and confirm Thunderbird finds the shared calendar through the second `calendar-home-set` href. DAVx5 is optional. A recipient who is also a grantee should answer an invitation from their own copy.

Native status for the release-4 outcome (on the 0.16 base): **pending** for macOS Apple Calendar, iOS Apple Calendar and Thunderbird; no native results are recorded for `0.2.0-beta.1` or any later release (above). No native-client session was exercised in Task 12; qualified disposable native sessions and trusted-TLS setup remain pending. This checklist is not a completed native acceptance record. Record any unavailable device, credentials, certificate, network reachability or missing observation as pending.

## Mail

Release 3 (mail encryption at rest; spec `docs/superpowers/specs/2026-10-20-zero-access-mail-design.md`, section 11). Run once per release against a server built from this branch, with TOTP enrolled on one of the two key accounts used.

Clients: Apple Mail on macOS and on iOS, Thunderbird, and an Android client (FairEmail or Thunderbird for Android).

For each client:
1. Add the account with the password (TOTP-enabled account: with an app password instead), then add it again with an app password. A client that offers OAuth or a master-user login must be refused with `Zero-access accounts log in to mail with the password or an app password.`, not with a bare wrong-password error; record how each client shows the refusal.
2. On the TOTP account, confirm the password alone is refused and an app password works (the mail protocols carry no TOTP code).
3. Receive a message from an outside sender (plain text, HTML, and one with an attachment); confirm each reads in the client, the attachment included.
4. Reply to a message; confirm the reply is delivered and a copy appears in Sent.
5. Forward a message with an attachment; confirm the recipient gets the attachment intact.
6. Move a message to another folder, flag it, and delete it (expunge or empty the Trash).
7. Create a folder and rename it.
8. Search on the server for a word in a subject and in a body, then for a sender.
   Confirm the matching messages appear and the client's local search agrees.
   Release 7 searches the sealed index built during the session. Record the first
   search's latency after a fresh login and whether the client ever shows
   `Search for this account is not available right now; try again shortly.`
   Confirm a server search on flags, size or date still works.
9. IDLE push: leave the client open on the inbox and send the account a message from outside; confirm it appears without a manual refresh.
10. Change the password through the account page; a client connected with the password is ended at its next command (IMAP `* BYE`, SMTP `421`, ManageSieve `NO` then the connection closes, POP3 closes; mail spec 3.3 and 4), so reconnect it with the new password and confirm mail reads again. Revoke an app password and confirm the client connected with it is ended the same way at its next command, is refused at its next connection, and that a client connected with the password or another app password keeps running.
11. Turn the vacation response on (through the client's vacation or ManageSieve setting, or JMAP `VacationResponse`), send the account a message from outside and confirm the sender receives the auto-reply and the message still reads in the client; turn it off and confirm no reply follows.

Server-side, after the run: `STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::za_tests` passes against the same build, as do `imap::imap_tests` and `jmap::jmap_tests` with `ZA_KEY_ACCOUNTS=1`, and the `Mail leak scan` line of that `za_tests` run (an automated check on the test server, not on the server exercised by hand) shows only stubs for the key accounts' messages.

## Invitations by email (release 5)

Release 5 (invitations by email, iMIP; spec `docs/superpowers/specs/2026-11-02-zero-access-imip-design.md`, section 8.7). Run against real Gmail, Outlook.com and iCloud accounts, once per release, against a server built from this branch. For `0.3.0-beta.1`, the first release that includes release 5, that is the published `fork-v0.3.0-beta.1` shipping artifact, whose `--version` reads `Stalwart Server fork v0.3.0-beta.1 (upstream v1.0.1 23b69755cb3cd8ecd952fe0443c5ac067a506184; source <commit>; clean)`; record the exact line and the binary's checksum with the results. For `0.4.0-beta.1`, it is the build named at the top of this checklist.

Preconditions: a deployment those providers reach, outbound through the relay with SPF and DKIM aligned for the key account's domain, and a key account with Apple Calendar, Thunderbird or DAVx5 connected. Item 7 needs a second key account.

Record the client, the provider and their versions, and what the client shows at once and after a refresh. For each provider:

1. Add the provider's address as a contact (CardDAV), then invite the key account from the provider: the email reads and the event appears after the next refresh. From an address that is not a contact: the email only.
2. Accept, then decline, then answer tentative in the calendar client: the provider follows each.
3. The provider moves the event, changes its title, then cancels it: the client shows each change and the cancellation.
4. A weekly series from the provider; decline one occurrence: the provider shows it declined.
5. From the client, invite the provider's address: the invitation shows the provider's own buttons and no Stalwart buttons; record how the client shows `1.1`. Accept at the provider: the client shows accepted. Move, then delete, the event: the provider updates, then shows it cancelled.
6. Open an invitation in Apple Mail and Thunderbird: record whether the mail client offers to add the event; the calendar ends with one copy.
7. Invite the provider with a second key account: that account gets no email and sees the invitation in its calendar (release 2).
8. An event created before release 5 with the provider as attendee (`5.3`): add an alarm, and the provider gets nothing; move the event, and the provider gets the invitation (spec 5.7).

Server-side, after the run: `STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::za_tests` passes against the same build, the SMTP queue is empty once the providers have accepted the mail, and the leak scanner's output shows the key account's items and events sealed.

Native status for release 5: **pending**. No provider or native-client session was exercised by the plan 15 execution, so this checklist is not a completed acceptance record. Record any unavailable provider, device, credentials, DNS alignment or missing observation as pending.

## Search and threads (release 7)

See the [search design](../superpowers/specs/2026-11-04-zero-access-search-design.md)
and [plan 16](../superpowers/plans/2026-11-07-zero-access-16-search.md).
Use a server build containing release 7. Record its version, source commit and
binary checksum, plus the OS, client version and protocol for each run.

Clients include Apple Mail on macOS and iOS, Thunderbird, an Android mail client
and the web client over JMAP. Use a key account on two clients for the thread
sync checks. Where a client lacks a named server operation, record it as
unavailable for that client.

1. Search the server by subject word, body word, sender and recipient. Search
   for a quoted phrase, a word inside a PDF attachment and a non-ASCII subject.
   Check the results against the messages that should match.
2. Sort by sender, subject and date on the server. For IMAP SORT, use
   Thunderbird's server-side sorting setting.
3. Confirm a reply and its original appear in the same conversation. Close the
   client, deliver another reply and confirm the thread includes it after sync.
4. Sync a second client on the same account and confirm it shows the same thread.
5. Delete one message in the thread, then delete the rest of the thread. Check
   both clients after each sync.
6. Move a message in a thread to a different folder. Confirm the thread view
   follows the move and the message is in the destination folder.
7. Import a few thousand messages through IMAP APPEND or the client's migration
   tool. Record the latency of the first server search and any occurrence of
   `Search for this account is not available right now; try again shortly.`
8. Restart the server and search again without a manual logout or login.
   Allow the client to reconnect. Confirm the persisted index still serves
   the matching results.
9. Change the password through the account page, reconnect with the new
   password and repeat the server search.
10. Keep the web client's WebSocket open for push while it sends keyed JMAP
    calls over HTTP. Deliver a message and verify push and the HTTP refresh.

Server-side, record the results of `za::za_tests`, `imap::imap_tests` with
`ZA_KEY_ACCOUNTS=1` and `jmap::jmap_tests` with `ZA_KEY_ACCOUNTS=1` from the
same source revision. Record the `Mail leak scan` line's linked search blob
and manifest counts for the key accounts. These counts come from the
automated test server.

Native status for release 7 is **pending**.

## JMAP calendars and browser sign-in (release 6)

See the [release 6 design](../superpowers/specs/2026-11-13-zero-access-jmap-calendars-design.md),
sections 7 and 9.8. The reference client's checks (Bulwark Webmail 1.21.2, static edition, against
key accounts with and without a second factor, a grantee and invitee, and an outside address at a
local SMTP sink), their setup and the assumptions to confirm are in
[`client-jmap.md`](client-jmap.md). Record each run there: the date, the client's version, the
server's commit and one result per row.

Its sign-in rows include the session rule (spec D19): after a key account's first invitation to
another key account, the browser stays signed in. Only a password change, a recovery or a
second-factor change ends a key account's browser sessions.

Native status for release 6: **pending**. No browser client was run by the plan 17 execution, and
its automated tests do not establish the client's behaviour, D29's state round trip across pages
included.
