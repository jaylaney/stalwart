# Building and testing the zero-access fork

See the [release policy](releases.md) for independent versioning, tags, upstream
provenance, and the release checklist. Record fork release changes in the
[fork changelog](../CHANGELOG-fork.md); the root `CHANGELOG.md` remains upstream history.

- Base: upstream Stalwart `v1.2.3` (commit `a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e`), merged through the `v1.1.1` checkpoint. The fork's own version is independent of it: `fork-release.toml` records both, the shipping `stalwart` package carries the fork version (`0.5.0-beta.1`, a candidate not yet published; the last published release is `0.4.0-beta.1` on upstream `v1.0.3`), and the internal crates keep upstream's `1.2.3` (the fork-owned `vault` crate keeps `0.16.25`). `stalwart --version` prints the fork version, the upstream tag and commit, and the source commit.
- Stores: one in-place upgrade is supported, from a store written by `0.4.0-beta.1` (OSS, single RocksDB node) to `0.5.0-beta.1`; its compatibility is pending the 1.2.3 upgrade's Tasks 11 and 12, and `CHANGELOG-fork.md` gives the operator's steps (backup, the vacation check and apply, the reindex order, rollback by restoring the completed snapshot with the old binary). The schema marker is unchanged (base 7), so it does not tell the two apart or stop an older binary opening a newer store. Any other source starts on a fresh store: a 1.x build cannot open a store written by upstream 0.16 or by the fork's 0.16-based releases (`0.1.x`), there is no conversion, and an installation moves by provisioning a fresh store (new setup tokens, new enrolment), keeping the old store and binary for rollback. The local-server scripts default to `.run-1.0/`, which a 1.2.3 build also opens.
- Package names: `-p http` is ambiguous (the dependency graph also holds the crates.io `http` crate, through hyper, reqwest, axum and others); select the fork's with `-p http@1.2.3`. `cargo fmt` rejects that form, so format it with `cargo fmt --manifest-path crates/http/Cargo.toml`.
- Toolchain: stable Rust via rustup. Xcode command line tools for RocksDB.
- On this machine rustup is installed via Homebrew (keg-only): `export PATH="/opt/homebrew/opt/rustup/bin:$PATH"` before using cargo. The curl installer in the plan is not needed.
- Build (tests): `STORE=RocksDb RUST_MIN_STACK=16777216 cargo build -p tests`
- Build (product, no enterprise code): `cargo build --release -p stalwart --no-default-features --features rocks`
- CalDAV suite (upstream, non-key accounts): `STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests webdav_tests`
- CalDAV suite against key accounts (added in plan 1, task 11): `STORE=RocksDb RUST_MIN_STACK=16777216 ZA_KEY_ACCOUNTS=1 cargo test -p tests webdav_tests`
- Vault unit tests: `cargo test -p vault`
- Leak regression test (plan 3): runs inside `za::za_tests` (`tests/src/za/leak.rs`); there is no separate test to select.
- Upstream's `cal_itip` sub-test is timing-sensitive (DTSTAMP index mismatch when a second boundary falls between two iTIP operations); rerun once before treating a failure there as a regression.
- The za suite (`za::za_tests`) now ends with the leak regression test (`tests/src/za/leak.rs`). On failure it panics with a list of violation lines, each `<where>: <what>`: `subspace 'X' key [...]: raw value contains <canary>` (a plaintext canary string found in a store key, raw value or decoded blob), `missing <prop>` or sealed-tree complaints (an unsealed or wrongly shaped iCalendar tree), and `display_name`/`dead_properties`/event-preferences not empty (plaintext fields on a sealed row). The subspace letter and key locate the record.
- Full verification: `cargo test -p vault -p groupware -p common`, then `za::za_tests`, then `webdav::webdav_tests` in both modes.
- Manual client checklist: `docs/zero-access/manual-checklist.md`.
- Known limits (spec 2): the running server holds plaintext while serving a request and receives the password on every CalDAV request; the authentication cache and the key cache are process-local and bounded (15 minutes idle, 60 minutes hard cap). From release 6 (its spec section 2): a browser session's live token, together with the stored token record, opens the account's keys for as long as its grant lives; the master key sits wrapped in the in-memory store for the life of an authorization code; and the server no longer receives the password on every request of a browser session, only at sign-in.
- rustfmt: `cargo fmt -p <crate> -- --check` works for most crates; for http use `cargo fmt --manifest-path crates/http/Cargo.toml -- --check` (cargo rejects `-p http@1.2.3` for fmt).
- Never open upstream issues or PRs from this fork (see AGENTS.md).
- Zero-access account API tests: `STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::za_tests`
- CalDAV suite against key accounts: `STORE=RocksDb RUST_MIN_STACK=16777216 ZA_KEY_ACCOUNTS=1 cargo test -p tests webdav_tests`. In that mode the `acl`, `cal_alarm`, `cal_scheduling` and `copy_move` modules run the four key-mode variants in `tests/src/webdav/za_variants.rs` (`acl`, `alarm`, `scheduling`, `copy_move`) instead of skipping.
- JMAP suite against key accounts: `STORE=RocksDb RUST_MIN_STACK=16777216 ZA_KEY_ACCOUNTS=1 cargo test -p tests jmap_tests`. Its calendar block is `za_variants::calendars` (release 6 spec 9.4): upstream's `calendar::{calendars, instance, alarm}` bodies run unchanged for key accounts, and `calendar_event`, `calendar_identity`, `calendar_notification`, `calendar_acl` and `calendar_availability` are variants in `tests/src/jmap/za_variants.rs`, each naming the upstream body it mirrors and the rulings that change its assertions.
- Key cache tuning (environment): `ZA_KEY_IDLE_SECS` (900), `ZA_KEY_MAX_AGE_SECS` (3600), `ZA_KEY_MAX_ENTRIES` (10000).
- Setup tokens expire after 7 days. The admin permission for `setup-token` is `sysAccountUpdate`.
- Account page origin (environment): `ZA_ACCOUNT_PAGE_ORIGIN`, e.g. `https://account.example.com`. Read once at startup; it is the only origin CORS allows on `/api/vault/*`. Unset, empty or not a valid header value leaves the vault API without CORS headers. Other responses keep the operator's own `Access-Control-Allow-Origin` (or permissive CORS) unchanged.

## Operating zero-access accounts

- Provisioning: an administrator with `sysAccountUpdate` calls `POST /api/vault/setup-token` with `{ "account": "<address>" }` for a user account that has no password credential and holds no data (the 409 reasons are in `CLAUDE.md`'s "Where release 3 lives"; at 1.0 they include "account already holds object metadata"); the response carries a one-time token (7 days). The user then calls `POST /api/vault/setup` with `{ "username", "token", "password" }` and receives the recovery key, shown once. No administrator ever chooses or sees the password.
- Marker: a key account's registry password credential holds the literal `$za$` instead of a hash. It classifies the account; the real verifier and key wraps live in the vault record. Credential edits through the registry API are refused for key accounts; password, recovery key, app passwords and TOTP are managed only through `/api/vault/*`.
- Corrupt or missing vault record: a key account whose marker has no usable record cannot log in (the refusal names `zero-access vault record missing` in the log). This only arises from data loss; recovery is operator intervention (restore the record from backup). There is no in-band reset: the server cannot recreate the keys.
- Key cache: unlocked keys are held per node in process memory only, never shared across a cluster or written to disk. Each node applies `ZA_KEY_IDLE_SECS` (sliding idle timeout, 900), `ZA_KEY_MAX_AGE_SECS` (hard cap from login, 3600) and `ZA_KEY_MAX_ENTRIES` (LRU bound, 10000), swept every 30 seconds; a node logs the effective values at startup. The cache also holds the keys of Bearer tokens that carry a secret, keyed by the fingerprint of the token as presented, suffix included, under the same idle and age limits. `SessionKeys` are attached by the HTTP layer for one request, from HTTP Basic or from a Bearer token that carries a secret, and by the IMAP and POP3 login handlers for the authenticated connection (mail spec 3.3; mail logins do not use the key cache: each derives afresh and the keys live in the connection's own state); WebSocket, EventSource, ManageSieve and SMTP sessions never hold them. From the 1.2.3 upgrade a connection lives only as long as the credential that verified it: a password session ends at a password, recovery or second-factor change, an app-password session when that app password is revoked, and an OAuth session at its signed expiry, its grant's deletion or a credential change. The session renews before its next command and is refused then (IMAP `* BYE`, SMTP 421, POP3 a silent close, ManageSieve `NO` then close); a WebSocket or EventSource stream is rechecked before each push and closed (WebSocket close 1008 "Authorization revoked"). An idle connection keeps its keys until its next command, wake or timeout (jaylaney/stalwart#111). A key login over HTTP is cached as a pair (a resident key-cache entry and an HTTP half keyed by its fill) fenced by per-account epochs; `CLAUDE.md`'s Caches paragraph has the layout.
- Browser sign-in (release 6 spec section 4): an OAuth token of a key account issued through the authorization-code flow carries the account's keys. Each token string is upstream's token, a `~` and a 32-byte secret in URL-safe base64, so a keyed access token is about 45 characters longer than upstream's. The device-code flow and the Bearer logins of IMAP, POP3, SMTP and ManageSieve stay keyless (D9). A token that carries a secret whose entry is gone, expired or does not open answers 401, as an invalid token does, and the refusal is not counted for banning (D7, D27); a client that refreshes on 401 then gets a new entry. Only a credential change ends the account's browser sessions: a password change, a recovery or a second-factor change (D19). Revoking an app password, a new recovery key, the self-check's repair and the first pin's rewrap do not; each still evicts resident keys, which the next request opens again from the token record (a request that crossed the write gets one 401, D23). A second-factor change (an enrolment, a replacement or a removal) ends the browser sessions for good: it also draws a fresh salt, so removing a second factor again does not bring back the tokens its enrolment ended. A grant's deletion ends that grant's sessions: a browser sign-out that revokes its grant evicts the token's cached entry and the account's resident keys from the HTTP key cache, on this node at once and on each other node by the broadcast, before the token record's cleanup; from the 1.2.3 upgrade a mail connection signed in with that grant's token ends at its next renewal. A request that crosses the revocation is served but caches nothing, and a keyed sign-in's cached entry ends shortly before its token's signed expiry (up to two seconds before; with one second left nothing is cached), so a client should refresh before `expires_in` (release 6 spec 4.6). After any grant deletion of the account, each of its password clients (a CalDAV client with HTTP Basic, say) verifies its password again on its next request. After an upgrade to release 6, every key account's existing OAuth token is refused once (the credential version changes from the vault revision to the binding), and the user signs in again. The token record is principal field 153 (`PrincipalField::ZeroAccessTokens`); the maintenance task's daily purge sweeps it and removes expired entries, superseded refresh entries and the entries of grants destroyed through the registry (D8), so such an entry opens nothing after the next run. At most 32 browser sign-ins of an account hold keys at once; the 33rd ends the one used least recently (D20). How long a browser stays signed in is upstream's refresh-token lifetime, thirty days without use by default; the release adds no setting.
- Deleting a key account's calendar (`Calendar/set` destroy or a CalDAV collection `DELETE`) is all-or-nothing on RocksDB, SQLite, PostgreSQL and MySQL: the calendar and its events go in one transaction, or nothing changes (release 6 spec 5.3); the store behaviour this relies on is pinned by a test on RocksDB and SQLite, and for PostgreSQL and MySQL it was read, not run. A calendar too large for one transaction (more than 5,000,000 bytes of deletions by the server's own count) is refused before any cancellation is sent: JMAP answers `forbidden` with "This calendar holds too many events to delete at once. Delete some of its events first.", CalDAV 403; the remedy is to delete some of its events first, then the calendar. A delete that meets a concurrent write to the account's calendars answers "try again" (JMAP `forbidden` with "Another process modified this calendar, please try again.", CalDAV 503), possibly after its cancellations went out, so attendees can hold a cancellation for an event that still exists until the delete is retried; a retry converges. It also answers "try again" when an event moved while the delete was prepared. The delete takes the calendar's members from the stored event records, so it also removes a second document stored at one name, and it removes every name an event has under the calendar. On FoundationDB and with a read replica (and the ephemeral store of web bootstrap mode) the delete is chunked and not fenced, as before: a failure in a later chunk leaves the earlier chunks' events deleted.
- A CalDAV `COPY` onto another name in the same calendar is refused for a key account (403 `no-uid-conflict`), as for an ordinary one.
- Invitations and token scopes: a token whose scope excludes calendars does not import pending invitations, on CalDAV or JMAP; only a password client, an app password or a token whose scope admits calendars runs the drain (spec 5.5). An account used only through a mail-only or contacts-only browser client therefore applies no invitation until such a client connects.
- Rollback below release 6: a binary built before release 6 (release 7's included) refuses a shared calendar's personal bundle that holds a colour (D14 fills that field from release 6 on), so a binary rollback, or a cluster that mixes the two, leaves a coloured shared calendar unreadable to the older binary.
- Test builds (`test_mode` feature) use weakened Argon2 parameters for new passwords and log a warning at startup; never deploy them.

## Searching key accounts

Release 7 builds a per-account search and thread index inside requests holding
that account's keys. The server derives the search key from the account's master
key and seals the index into blobs linked to the principal document. Field 152
on the principal holds the clear, keyed-tagged manifest. Each server process
loads the index into memory while the account is in use.

The server reads these environment variables at startup and logs the effective
configuration. Unset, malformed and zero values use the defaults. The memory
and account sizing defaults remain provisional. The
[search qualification report](superpowers/plans/2026-11-07-zero-access-plan16-outcome.md)
keeps the historical unoptimized sizing, optimized cold-cache and shipping restart
results separate, with their source revisions and unresolved anomalies. Those
experiments do not qualify the defaults for all workloads. PR 84 retired the
transient skip threshold; the sizing defaults stay unchanged.

| Variable | Default | Meaning |
| --- | ---: | --- |
| `ZA_SEARCH_MEM_MB` | 1536 MiB | Per-process budget for loaded content parts and their transient allocations. |
| `ZA_SEARCH_THREAD_MEM_MB` | 256 MiB | Separate soft per-process budget for thread parts and their transient allocations. |
| `ZA_SEARCH_ACCOUNT_MAX_MB` | 512 MiB | Per-account cap for the sealed content chain. Applies to loads and extensions. |
| `ZA_SEARCH_IDLE_SECS` | 900 s | Idle time after which a loaded index can be evicted. |
| `ZA_SEARCH_PASS_CAP` | 48 items | Admitted-item limit checked at the next insert boundary. |
| `ZA_SEARCH_PASS_MB` | 32 MiB | Opened message bytes limit checked at the next insert boundary. |
| `ZA_SEARCH_PASS_HIDDEN_KB` | 32 KiB | Reserved hidden thread bytes limit checked at the next insert boundary. |
| `ZA_SEARCH_PASS_MS` | 2000 ms | Elapsed-time limit checked at the next insert boundary. |
| `ZA_SEARCH_WAIT_SECS` | 30 s | How long a content request keeps completing passes before refusing. |
| `ZA_SEARCH_SEGMENTS` | 16 | Thread-blob and content-chain compaction threshold, also the tiered content merge fan-in. |
| `ZA_SEARCH_CHECKPOINT` | 1000 records | Update-only records that trigger a manifest-only checkpoint. |
| `ZA_SEARCH_ABSENT_RETRY_SECS` | 10 s | Retry window for an absent message or index blob before absence is treated as loss. |
| `ZA_SEARCH_PAD_MIN` | 65536 bytes | Exact publishing target for the hidden thread section and minimum thread compaction padding class. |

An owned pass finishes its compaction and transaction before the content wait
deadline is checked again. Request latency can therefore exceed both the pass
admission interval and the content wait duration.

`K = 16` is a format constant. A change requires a format bump and rebuild.
The startup refusals below use the encoded record bound `R = 304` bytes and
alias length `a = 15` bytes. The server prints the actual values in place of
the placeholders.

```text
ZA_SEARCH_PAD_MIN={value} is below {min_pad} = ZA_SEARCH_PASS_HIDDEN_KB·1024 + R + (K − 1)·a + 4; refusing to start
ZA_SEARCH_PASS_CAP={value} is above {max_pass_cap} = floor(ZA_SEARCH_PASS_HIDDEN_KB·1024 / (R + (K − 1)·a)); refusing to start
ZA_SEARCH_ACCOUNT_MAX_MB={value} is above {max_account_mb} = floor(ZA_SEARCH_MEM_MB / 3); refusing to start
ZA_SEARCH_SEGMENTS={value} is outside 2..=255; refusing to start
```

Size the per-process content and thread budgets separately. Content requests
can be refused when content will not fit. A thread load evicts eligible
idle parts and may exceed its soft budget, with a trace for the overrun.
Set the same `ZA_SEARCH_ACCOUNT_MAX_MB` on every node of a cluster. The
suspended flag lives in the shared manifest, so nodes with different caps can
undo each other's suspension and repeatedly rewrite the manifest on requests.

The fixed `ZA_SEARCH_*` trace details identify passes, rebuilds, suspension,
refusal, eviction and errors using account or document ids, counts, sizes,
versions and reason classes. A content request that cannot obtain a current
content part returns
`Search for this account is not available right now; try again shortly.`

Loads are single-flight per account and part. Map refresh
reads the authenticated manifest and required Thread blobs. The Content
flight prepares the optional model outside the shared index guard and
publishes it only against the exact target. An optional Content failure
can refuse the Content request while a validated Map remains available.

A missing message blob within its retry
window aborts the pass and keeps the document pending. The pass preserves
the matching attempt count, using zero when there is no previous count.
Non-absent transient failures also stay pending, regardless of the persisted
attempt count. The old `ZA_SEARCH_SKIP_AFTER` environment variable is ignored.
A persistent transport or configuration fault may hold Content freshness until
it is repaired; recovery retries the pending message without a rebuild.
Actual failed account passes, including required loads and writes, use a resident-entry
cooldown of 1, 2, 4, 8, 16, then at most 30 seconds. Changing failing documents or
operations does not reset that streak. Deferred callers share at most one authenticated
manifest check per second; they perform no index-blob load, replay, message open or
write merely to check for progress. A Content waiter can notice another node's progress
before its local retry time, while retaining the original request deadline and normal
current-view validation. Expiring a caller deadline during a loader wait adds no
backend failure, abort trace or cooldown; an earlier actual failure is preserved.
An acknowledged own-abort write preserves and rebinds that failed probe even when
it also updates reconciliation-bound or suspension bookkeeping. Diagnostic-only
updates do not reset the delay; explicit clearing or meaningful progress does.
Failed observations do not establish a manifest
generation or extend the probe deadline. Unchanged abort manifests are not committed
again. Each failed probe emits one fixed-reason abort, with document ID and proposed
diagnostic attempt count when a message open caused it. Raw infrastructure faults
may add fixed backend and operation classes, never the error payload or its stored
key/value context; secondary diagnostic-write errors do not duplicate the abort.
Allowed compaction fallback emits a separate
`ZA_SEARCH_COMPACTION_SKIPPED` event with reason `allowance`; a later failure
still emits its one actual abort. No raw archive bytes or message content are logged.
A proved `Archive access failed` error from stored archive validation is parse loss;
unknown errors and missing codec keys remain transient. The healthy prefix and later
index bookkeeping wait for repair and are replayed only at permitted probes. This can
leave newly created/imported messages with singleton returned IDs until a successful
publication joins them to another thread; earlier responses retain their original IDs
and ordinary stale-ID rules still apply. Mutation requests themselves remain committed.
The bound is per node/resident entry, so restart or eviction allows a fresh probe.
Eviction can forget the first absence time and extend the effective window.
The existing 30-second key-sweep event also sweeps idle search entries, without
requiring another keyed request; active readers, loads and passes remain protected.

A lost or corrupt thread index rebuilds on the next keyed request and publishes
a new identity epoch. Clients with sync states that cross that boundary need to
resync. Isolated content loss rebuilds content without changing thread identity.
If a blob store incorrectly answered “not found,” repair it and then run the
upstream per-account reindex task (`Task::AccountMaintenance`, type `Reindex`).
For a key account, the task resets the search index through its destroying
marker so the next keyed request can rebuild.

Run the ignored benchmarks by name in separate processes. Each creates its own test server.
The [plan 16 qualification report](superpowers/plans/2026-11-07-zero-access-plan16-outcome.md)
records the final passing hosted workflows and the head-specific local evidence.
Task 19 remains incomplete: mutation exceptions, native clients, networked-store
timing, physical multi-node verification and provisional sizing remain open. The
[evidence index](superpowers/plans/2026-11-14-zero-access-search-evidence-index.md)
links the detailed historical reviews and execution reports.

```sh
STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::search_bench::format -- --exact --ignored --nocapture
STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::search_bench::system -- --exact --ignored --nocapture
```

The thread, index, differential and search leak modules run inside
`za::za_tests`. Run the integration suites one at a time.

```sh
STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::za_tests
STORE=RocksDb BLOB_STORE=FileSystem RUST_MIN_STACK=16777216 cargo test -p tests za::za_tests
STORE=RocksDb RUST_MIN_STACK=16777216 ZA_KEY_ACCOUNTS=1 cargo test -p tests imap::imap_tests
STORE=RocksDb RUST_MIN_STACK=16777216 ZA_KEY_ACCOUNTS=1 cargo test -p tests jmap::jmap_tests
```

## Browser sign-in and JMAP calendars

Release 6 ([design](superpowers/specs/2026-11-13-zero-access-jmap-calendars-design.md),
[plan 17](superpowers/plans/2026-11-14-zero-access-17-jmap-calendars.md) and its
[outcome note](superpowers/plans/2026-11-14-zero-access-plan17-outcome.md)) serves a key
account's calendars to a JMAP client in a browser. A JMAP write runs the same key-account
pipeline as CalDAV (`groupware::calendar::pipeline`), so it stores what the CalDAV write of the
same tree stores.

Served for a key account (spec 6.2), to the owner and to a grantee under the rules CalDAV applies:

- `Calendar/get`, `/changes`, `/query` and `/set` (less `shareWith`);
- `CalendarEvent/get`, `/query`, `/queryChanges`, `/set`, `/changes`, and `/parse` for the keyed
  owner;
- `ParticipantIdentity/get` and `/changes`, and `/set`'s switch of the default identity;
- the session and principal objects advertise the calendar capability for every token; a keyless
  token meets the refusal per method (D13).

Still refused (spec 6.11):

- `Calendar/set` `shareWith` (set error `forbidden`, "Calendar sharing is managed on the account
  page."); sharing stays on the account page;
- `CalendarEventNotification/*` and `CalendarEvent/copy` (`accountNotSupportedByMethod`);
- per-user event data, drafts and participant-visibility flags;
- object metadata on calendars and events;
- inline attachment blobs (the download is denied; a write with a `blobId` link is refused);
- `ParticipantIdentity/set` create, update and destroy;
- `Principal/getAvailability` does not serve a key principal's own availability; for a key
  principal that is a member of an ordinary group with calendars it returns that group's busy
  periods (inherited; no sealed data is read).

Traces: from release 6, an authorization code no longer appears in a traced request URL or a
traced `Referer` as a query parameter named `code`, for any account; the value of every such
parameter is traced as `[redacted]`.

The release ships no client. The reference client's manual checklist is
[`zero-access/client-jmap.md`](zero-access/client-jmap.md); it has not been run.

Text search of a key account's events (`text`, `title`, `description`, `location`, `owner`,
`participant`) is matched in memory per request, over the unsealed view of each candidate, with
the index's own code for terms and conditions (D12). A key account has no calendar search
documents, so a text query without a time range opens every event of the account and holds their
terms for the request. `query::text_query_cost` measured, in the za suite run of plan 17's final
matrix on release 6's final source (`a5e45dc2f`; a debug build on local RocksDB, macOS), 300
events opened for one text query without a time range in 402 ms, and 10 events for the same
query within one day in 17 ms; memory was not measured.

Each object of a `/set` for a key account is its own commit (D3). A store error on one object
answers that object and every later one with the set error `forbidden` and "The server could not
complete this change, try again."; the objects before it stay committed, and the method does not
fail (D28).

A keyed JMAP request whose token's scope admits calendars, and that holds a `Calendar`,
`CalendarEvent` or `ParticipantIdentity` call that parsed with its capability in the
scope-filtered `using`, runs the drain once before dispatch, so an account used only from a
browser applies its invitations (spec 5.5). Default alerts are written into the event by value
when it is saved (D11), and the `/set` answer does not carry them. Destroying a calendar through
JMAP sends cancellations, as a CalDAV collection `DELETE` does (D16), and deletes the calendar
with its events in one transaction on the stores named under "Operating zero-access accounts".
A grantee's event state from `CalendarEvent/get`, `/query` and `/set`, and from `/changes` and
`/queryChanges` (from the initial state in one page, from an exact state, or continuing an
exact-origin paged sync), lies at or above the sharing boundary, so a sharing change does not
leave a client that follows the protocol unable to sync; a paged sync from the initial state
still ends below a boundary above its last event change, and its next call is refused until an
event is written, the client syncs in one page, or it takes its state from `/get` or `/query`
(spec 6.8).

## Invariant 9 exceptions at 1.2.3

Invariant 9 says ordinary accounts take upstream's code paths; `CLAUDE.md` lists the exceptions.
The 1.2.3 upgrade's Task 3 reviewed each against upstream `v1.2.3`. Its outcome note's
"Invariant 9 dispositions" table gives the call sites and regression tests; the decisions and
what an ordinary account sees:

| Exception | Decision | Effect on an ordinary account |
| --- | --- | --- |
| IMAP SAVE resolves composite `$` sequences against the captured previous result | keep | A composite such as `$,5` resolves against the last result without waiting for the command's own result; upstream resolves only a bare `$` |
| Permanent destruction runs the search inventory cleanup | keep | One full blob-link scan per destruction of an account with neither vault nor manifest |
| Key harvest decided per recipient after the delivery outcome | keep | Refused, failed, duplicate and no-write Sieve outcomes no longer contribute keys |
| Pre-authentication masking of raw protocol input (issue #20) | keep | Raw input before login traces `[redacted]` on IMAP, POP3, ManageSieve, SMTP and the OAuth form |
| No Bearer value in an authentication error (ruling 171) | retire as a fork exception | None beyond upstream: upstream 1.2.2 no longer attaches an undecodable token to the error; a test stays as a guard |
| `authorization`, `proxy-authorization` and `cookie` headers redacted in traces | keep | These headers trace `[redacted]` |
| `RuleExpansionError` carries ids, not the stored tree | keep | The trace names the account and document ids |
| Reads holding an RCPT and a DATA or BDAT command masked (R41) | keep | Such a pipelined read traces `[redacted]` |
| Vacation compile reason names its position only | keep | The reason reads `compile error at line N, column M` |
| Vault-absence assertion on every ordinary writer | keep, and extended to upstream's shared CalDAV writer and, from the whole-branch review (B1), the HTTP RSVP's attendee-copy sync | One assertion read per commit chunk; an RSVP copy sync that loses to setup is skipped and the RSVP answers `Recorded` |
| `CalendarIdentity` (250) log record beside each calendar or event deletion, rename or move | keep | One extra `Logs` row per such change |
| `~` suffix stripped from a token with the server's header | keep | An ordinary token with a `~` suffix opens as the token without it, then meets upstream's checks (401 on a forged suffix) |
| A successful token-endpoint answer is untraced | keep | Granted token answers are not traced |
| `code` query values masked in traced URLs and `Referer` | keep | Traced URLs read `code=[redacted]` |
| JMAP download name and `accept` type masked in traced URLs and `Referer` (whole-branch review B2, the project owner's decision of 2026-12-13) | keep, new | A traced `/jmap/download/{accountId}/{blobId}/{name}` path reads `[redacted]` for the name and any later segment, and every `accept` value reads `[redacted]`; operators no longer see a downloaded file's name or type in traces. A `Referer` that is neither an origin form nor `scheme://`, a download URL percent-encoded inside another parameter and other spellings of `accept` pass unmasked; none is a URL the router serves as a download |
| `is_server_code` shape check | retire | A malformed device code answers upstream's `invalid_grant` instead of `expired_token`; a well-formed missing device code still answers `expired_token`, a missing authorization code `invalid_grant`, a valid pending device code `authorization_pending` |
| A consent token with a 43-character suffix accepted for an ordinary account (FA-11) | keep, as a residual | The suffix is stripped and the consent token accepted |

The whole-branch review's A1 adds one cost for every account, listed after the exceptions in `CLAUDE.md`: a cached `account()` lookup per renewal of a session opened with an app password or API key that holds no verified credential and is not impersonated. IMAP renews the token on most mailbox commands (`SessionData::refresh_access_token`), so an ordinary account's app-password or API-key IMAP session pays that lookup on most mailbox commands, not only after an invalidation.

The upgrade adds four exceptions, each in `CLAUDE.md` with its reason and removal condition:
the legacy vacation conversion (temporary; every account's legacy vacation script is converted at
an `apply` start), stale-read trace redaction (a session's raw reads trace `[redacted]` between an
invalidation of its account's credentials and its renewal), and the registry fence of masked
addresses and working hours (an ordinary write that loses the race to setup is refused; each
working-hours write pays a fresh vault read and an uncached Account read), and, from the
whole-branch review's B2, the mask on a JMAP download's name and `accept` value in traced URLs and
`Referer` headers. Task 5's per-request
costs for every account are listed after the exceptions in `CLAUDE.md`.

### Test accounts of the 1.2.3 upgrade

The upgrade's new za modules use synthetic accounts named
`upgrade-<module>-<case>-<role>@example.com`, with the module components `passkey`, `masked`,
`hours`, `auth`, `search`, `vacation`, `imip`, `dav`, `jmap`, `imap`, `mail` and `product`, and
external senders at `remote.test`. Each case owns its names across the shared suite; check the
module before adding one. Allocated so far:

- `upgrade-passkey-*` and `upgrade-masked-*`: `tests/src/za/upgrade_passkey_masked.rs` and its
  `upgrade_passkey_masked/` modules (owners, controls and the protected-state fixtures), with the
  catch-all domain `upgrade-masked-catchall.test` and the senders `dmarc-masked-mail` and
  `dmarc-masked-refresh` at `remote.test`; the product check `tests/product/upgrade_passkey_masked.py`.
- `upgrade-auth-*`: `tests/src/za/upgrade_http_auth_cache.rs`,
  `upgrade_open_session_renewal.rs` and `upgrade_stream_renewal.rs` (`-key`, `-plain` and
  `-target` roles per case; the whole-branch review's `secondary_across_setup` uses
  `upgrade-auth-secondary-setup@example.com`).
- `wh-*` (working hours, Task 4, before the naming rule was applied; kept by the project owner's
  decision of 2026-12-12): `tests/src/za/upgrade_working_hours.rs` and its `upgrade_working_hours/`
  modules.
- `mdn-*`: key-mode `jmap_tests`' `za_variants::protected_mdn` (`mdn-pending`,
  `mdn-pending-caller`, `mdn-plain`).
- The ordinary resources `imip-room` and `imip-equipment` and the passwordless
  `imip-resource-pending`, in `imip::inbound`.
- Search (Task 6) and the mail and calendar tasks kept the release 3 numbered families:
  `keymail69` to `keymail75` and `plainmail60` are the search upgrade cases in
  `tests/src/za/mail/{search,index}.rs`; the legacy vacation cases in
  `tests/src/jmap/mail/legacy_vacation.rs` use the suite's own users with senders at
  `remote.org`. The next free `keymail` and `plainmail` numbers are 78 and 68 (`CLAUDE.md` lists
  who holds 61 to 67, 76 and 77).

## Merging upstream

The current integrated upstream base is Stalwart `v1.2.3`, commit
`a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e`, merged from `v1.0.3` through the `v1.1.1`
checkpoint by the plan
[`2026-12-07-stalwart-1.2.3-upgrade.md`](superpowers/plans/2026-12-07-stalwart-1.2.3-upgrade.md),
whose [outcome note](superpowers/plans/2026-12-07-stalwart-1.2.3-upgrade-outcome.md) holds the
conflict ledger, the hook censuses and the decisions; it supports a direct upgrade of a
`0.4.0-beta.1` store. The fork version is recorded in `fork-release.toml`. The fork moved from `v0.16.27` through v1.0.1 by the plan
[`2026-10-27-stalwart-1-upgrade.md`](superpowers/plans/2026-10-27-stalwart-1-upgrade.md); its
[outcome note](superpowers/plans/2026-10-27-stalwart-1-upgrade-outcome.md) records the merge, the hook
inventory, the conflict ledger and the qualification. The 0.16-based line (`0.1.x`) is not
maintained, and its stores do not open on 1.0.

Plan each future upstream integration separately. Merge a verified release tag, never the
tip of `main`, in an isolated branch/worktree; never rebase the published branch or add an
`upstream` remote. For example, when integrating the next 1.2 release:

```sh
git fetch https://github.com/stalwartlabs/stalwart.git tag v1.2.4 --no-tags
git rev-parse 'v1.2.4^{commit}'
# Verify the commit against upstream's published release before merging.
git merge --no-ff v1.2.4
```

Then, in the same branch:

- Update `upstream_tag` and `upstream_commit` in `fork-release.toml` and add the same tag
  and full commit to `PINNED_UPSTREAM_TAGS` in `scripts/release/verify_product.py` on the
  merge branch. The verifier checks that the tag names the pinned commit, the commit is
  an ancestor of the source, no newer known release is in the source's history, and the
  version matches `crates/common/Cargo.toml`. Release checkouts use the table when they
  have no upstream tags. Run
  `python3 -B scripts/tests/test_release_metadata.py` and
  `python3 -B -m unittest discover -s scripts/release -p 'test_*.py' -v`.
- Re-read the merge hotspots and silent dependencies that `CLAUDE.md` lists, with the
  upstream changes to each. The exhaustive matches (the IMAP and JMAP filter and sort
  classifications, `Server::za_has_tasks` over `Task`) stop the build on a new variant on
  purpose; classify it.
- Run the gates. `python3 -I scripts/tests/ci_steps.py` (the workflow check) and
  `python3 -I scripts/tests/test_gates.py` run in CI's Check Style job. Dispatch
  `test.yml` on the branch. The [retention pipeline](../scripts/tests/README.md) runs weekly
  and on manual dispatch. It shares one instrumented build across three isolated coverage
  groups, captures ordinary listings in parallel, and validates their evidence before checking
  `tests/qualification/baseline-0.16.27.json`. The other jobs run every suite, the independent
  CalDAV client and the fresh-store restart gate.

Qualification uses public upstream and fork tests, with no private upstream suite dependency
(upstream's `stalwart-tests` slots compile only under `--cfg stalwart_tests`, which no build
here sets). Record exact candidate commands and results. A merge decides, before it ships,
whether it supports an in-place upgrade from the released fork, as the 1.2.3 upgrade did with a
two-binary upgrade test; a merge that changes the store's schema version needs a fresh store
again unless it ships a conversion. Back up the database, blob
store and configuration and verify restoration before testing existing data; replacing only
the binary is not a rollback guarantee.

Merge hotspots: `CLAUDE.md` lists them per release, and the upgrade outcome note's hook
inventory gives each fork hook in an upstream file with its contract and guarding tests.
The two oldest remain the most conflict-prone: `crates/common/src/auth/authentication.rs`
(the marker diversion in `route_auth_request`) and `crates/http/src/auth/authenticate.rs`
(the keyed cache pair, the generation fence and the impersonation marker inside upstream's
auth cache). The 1.2.3 upgrade's re-read lists, by task, are in `CLAUDE.md` (paragraphs headed
"The 1.2.3 upgrade's ..."), and its outcome note's "Hook census" names every hook that moved.

Storage checks at every merge (preserve stored struct layouts and verify upstream
migration effects explicitly; ciphertext rides in existing fields and moves with them):

- calcard: sealed bundles embed calcard's rkyv layout for `ICalendarEntry` and
  `ICalendarParameter`. At 1.0 calcard is a workspace crate (`crates/calcard`), so it changes
  with upstream merges. If a merge changes that layout, old bundles need a versioned reader
  keyed on the bundle format byte before the binary ships; the user's key is available at
  login, so lazy re-sealing is possible. At 1.0 dead properties no longer ride in the
  `X-ZA-EXTRA` bundle: they are object-metadata containers (`seal::container`), so a change
  to `types::metadata` needs the same check.
- Numeric collisions: these values sit in gaps upstream has not used; confirm the merge did
  not take any of them. `PrincipalField::ZeroAccessVault = 150`,
  `PrincipalField::ZeroAccessPins = 151`, `PrincipalField::ZeroAccessSearch = 152` and
  `PrincipalField::ZeroAccessTokens = 153` are in `crates/types/src/field.rs`;
  `ACCOUNT_IS_KEY_ACCOUNT = 1 << 9` is in `crates/common/src/auth/mod.rs`. `VanishedCollection::CalendarIdentity = 250`
  (`crates/types/src/collection.rs`) separately reserves a log-collection byte; preserve
  existing 251–254 and check this reservation at the same merge gate. The UID lease's first
  byte, `ZA_UID_LEASE_PREFIX = 27` in `Subspace::System`, is checked at compile time against
  upstream's `SystemKind` bytes (`system_kind_byte`, an exhaustive match in
  `crates/common/src/za/lease.rs`).
- Visibility policy: upstream code that derives data (time ranges, alarms, the UID index,
  the privacy flags from `CLASS` under field policy 2) reads only properties the policy
  keeps visible; a merge that adds a new derived value must be checked against
  `crates/groupware/src/calendar/seal/policy.rs`.
- Generated files (`crates/registry/src/schema/*`, `crates/trc/src/event/
  enums.rs`) carry no fork edits; take upstream's version outright.

Regression net after a merge, in this order: `cargo test -p vault`, `-p groupware`,
`-p common`, `-p http@1.2.3 --lib --bins --features test_mode,enterprise`; `za_tests` and
`za::cache_swap::cache_swap_tests`; `webdav_tests`, `imap_tests` and `jmap_tests` in
baseline and `ZA_KEY_ACCOUNTS=1` mode; the product build warning-free; then the CI dispatch
above. The key-account mode of the upstream suites is the real guard: it runs upstream's
own tests against sealed data.

## Sharing key calendars

Two setup-complete key accounts can share an owner calendar at `view` or `edit` through
`POST /api/vault/shares`, `/api/vault/shares/grant` and `/api/vault/shares/revoke`.
See [the sharing API](zero-access/calendar-sharing-api.md) for request bodies, pinning,
exact refusals, measurement conditions and the privacy boundary. The owner pins the grantee's
current public key before granting; a first-use pin is accepted, with out-of-band comparison
recommended when confirming it. Revoke by the stable grant id because aliases can move.
The first grant converts all historical events; later grants use the converted ring.
Revocation rotates future-write keys and does not reseal existing ciphertext.
Apple assisted discovery is on by default; Thunderbird can use a second home-set href with
it off. Pubsub must reach every node for prompt cache invalidation. Missed broadcasts can
leave resident keys until the existing hard cap, although current ACL/ring checks reject
fresh revoked access. Use disposable accounts for the manual checklist.

Release qualification runs the following commands sequentially; suites share listener ports.
The benchmark and native checklist are separate gates. The key-mode JMAP gate must actually
reach `za_variants::calendars`, which runs upstream's calendar bodies and the calendar variants
(release 6 spec 9.4). `RUST_TEST_NOCAPTURE=1` can expose its progress marker
(`Running key-account Calendar tests...`) while retaining the exact Cargo arguments below.

```sh
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
cargo fmt --all --check
cargo test -p vault -p groupware -p common
cargo test -p http@1.2.3 --lib --bins --features test_mode,enterprise
STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests za::za_tests -- --nocapture
STORE=RocksDb RUST_MIN_STACK=16777216 cargo test -p tests webdav::webdav_tests
STORE=RocksDb RUST_MIN_STACK=16777216 ZA_KEY_ACCOUNTS=1 cargo test -p tests webdav::webdav_tests
STORE=RocksDb RUST_MIN_STACK=16777216 ZA_KEY_ACCOUNTS=1 cargo test -p tests jmap::jmap_tests
cargo build --release -p stalwart --no-default-features --features rocks
```

The [plan 14 outcome](superpowers/plans/2026-10-23-zero-access-plan14-outcome.md) records actual automated
results, temporary measurement instrumentation, limitations and pending native/review gates.
No passing automated suite establishes native client behavior, SQL or multi-node execution.

Release-4 merge dependencies: preserve the strict carrier/domain codecs and complete ring
identity checks before resolver/cache use; every event/link physical write must retain its
fresh calendar/vault/Account/event fences before conversion or grant publication. Conversion
keeps O(N) ids and at most 100 payload snapshots, commits each event separately and counts
only acknowledged work. Endpoint invalidation/boundary completion follows acknowledged writes.
Recheck `crates/common/src/cache/principals.rs` quiet catch-all propagation;
`crates/groupware/src/scheduling/event_cancel.rs`'s `itip_cancel_from_snapshot` seam;
`calendar/delegation.rs`'s pre-finalize owner-only second run and `za_finalize`;
`crates/dav/src/calendar/update.rs`'s two finalize branches and retained writer/owner identity;
DAV URI admission, discovery, sync/rename boundaries and all event writers; and
`crates/http/src/api/{vault,shares}.rs` dispatch, authentication, guards and mutation ordering.
Upstream changes to snapshot/finalize, cancel payloads or raw NothingToSend/empty distinctions
need the owner/delegated lifecycle differential suite and transparent mutation qualification.
