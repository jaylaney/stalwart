# Independent Python CalDAV client CI

The `caldav-client` job follows `zero-access`. It builds the non-enterprise RocksDB product without
`test_mode` and runs python-caldav's unmodified calendar and scheduling test classes, then this
fork's stricter client flows, sequentially for ordinary and key accounts.

The third-party suite is pinned to python-caldav **v3.3.1**, commit
`111ae14b875f40d100d5259820f10210f00e20f9`. `tests/caldav_client/requirements.txt` pins its runtime,
build, and external-test dependencies for Python 3.12; embedded servers, Docker services, and the
separately released server-compatibility checker are deliberately not installed. The upstream source
is
[python-caldav](https://github.com/python-caldav/caldav/tree/111ae14b875f40d100d5259820f10210f00e20f9).

Run from the repository root (stable Rust and Python 3.12):

```sh
cargo build --release -p stalwart --no-default-features --features rocks
git clone --no-checkout https://github.com/python-caldav/caldav.git /tmp/python-caldav
git -C /tmp/python-caldav checkout --detach 111ae14b875f40d100d5259820f10210f00e20f9
python3.12 -m venv /tmp/caldav-venv
/tmp/caldav-venv/bin/python -m pip install -r tests/caldav_client/requirements.txt
/tmp/caldav-venv/bin/python -m pip install --no-deps --no-build-isolation /tmp/python-caldav
/tmp/caldav-venv/bin/python -m unittest discover -s tests/caldav_client -p test_runner.py -v
/tmp/caldav-venv/bin/python tests/caldav_client/runner.py \
  --binary target/release/stalwart --caldav-source /tmp/python-caldav
```

Use `--mode plain` or `--mode key` to narrow a diagnostic run. The normal CI command runs both. The
runner attempts both modes even if one fails; each has a fresh server and store. The runner never
uses `.run/` or an existing server: it creates a private temporary RocksDB store, chooses a high
port, generates administrator and account credentials, configures the server through public registry
JMAP, stops/reaps recovery mode, and starts normal mode. Recovery mode briefly binds `[::]` before
the normal loopback-only listener starts. Background application downloads are disabled during
bootstrap to keep this CalDAV fixture self-contained. Key accounts use the public vault setup-token,
setup, and password-rotation endpoints. Credentials, recovery material, and the temporary store are
removed on exit. Logs are removed by default. Optional `--log-dir /absolute/new-directory` retains
only per-mode sanitized server and pytest logs in a new private directory; existing directories,
symlink paths and parent traversal are refused. Known generated passwords, setup tokens, recovery
keys and directly derived credential representations are redacted before log retention or console
output. Both server modes use warning-level tracing. The runner clears `PYTHON_CALDAV_COMMDUMP` and
`PYTHON_CALDAV_DEBUGMODE` so caller settings cannot write request dumps outside the fixture. CI
uploads only the four allowlisted sanitized logs on failure, with three-day retention; fixture
stores, users/config files and vault responses are never exported.

The upstream documented external-server JSON configuration is generated in a private suite
materialized with `git archive` from the pinned commit. Modified tracked files and untracked local
configuration in the source checkout never enter the executed suite.
`PYTHON_CALDAV_TEST_EMBEDDED=0`, `PYTHON_CALDAV_TEST_DOCKER=0`, and `PYTHON_CALDAV_TEST_EXTERNAL=1`
select only the disposable server. Explicit pytest class selectors and checked-in per-mode
manifests require 72 cases for ordinary accounts and 77 for key accounts. The five additional
key cases live in `test_sharing.py`, which the runner selects only for key mode. The plugin rejects
missing classes, individual tests, parameter cases, strict flows, reports, or filtered/deselected
runs. The runner clears caller pytest options and third-party plugin autoloading.

`tests/caldav_client/compatibility.json` is the reviewed exception policy. Every feature change and
expected skip/xfail needs an explanation. The per-mode policies duplicate their shared records,
keeping each account mode independently reviewable; at 1.0 the ordinary-account policy also holds
two records of its own (below). The runner rejects unknown
feature names; the plugin fails unlisted skips, xfails, xpasses, missing policy tests, and stale
exceptions that start passing. It does not inherit the upstream `stalwart` profile's broad flags.
Upstream's `testCheckCompatibility` intentionally skips because the optional server tester's
released feature matrix does not cover this pin (see upstream `pyproject.toml`).

The release 4 key-account sharing flows now require client discovery and view/edit CRUD,
principal-specific display names and colours, sequential stale/fresh/unconditional
calendar-property ETag behavior, revoke/regrant/rename/sync, delegated scheduling to Carol,
and Bob's own-copy and shared-source replies. Public contact lookup/pin and grant/revoke APIs
establish the fixtures; each actor's python-caldav client performs DAV operations. Recipient
polling reads Bob's or Carol's exact own default calendar, so a same-UID shared source cannot
satisfy an invitation assertion. The stale ETag check is sequential client coverage; the Rust
pause test remains the deterministic I1 race proof. Cross-user free/busy and external iMIP remain
outside this client matrix. The earlier local invitation, reply, cancellation and three-account
delegation flows remain mandatory in both modes.
Key-account delegation follows the attendee-token visibility rules in invitations design section
3.3. The strict tests assert read-back event data, client-side recurring exceptions and adjacent
instances, attendee `PARTSTAT` after authenticated drains, and organizer-mediated delegation.
Upstream's automatic scheduling invitation test returns early once an event appears, so these
additional assertions are necessary. The 15-second polling limit intentionally stays below the
drain's 30-second retry deferral, so a failed initial drain cannot hide behind a later retry.
The sharing polls reject a state observed at or after their monotonic deadline and temporarily
set each client's HTTP inactivity timeout to the remaining budget, restoring its prior setting
afterward. This does not guarantee absolute socket cancellation at the deadline.
Server-side all-day and exception expansion remain known gaps tracked by the precise upstream
expected failures; the mandatory client-side recurrence flow does not cover or compensate for those
gaps. vdirsyncer and native/physical client acceptance remain separate work.

The pinned local run on 2026-10-25, on the 0.16 base, passed the 72-case ordinary manifest (66
passed, one skipped, five xfailed) and 77-case key manifest (71 passed, one skipped, five xfailed).
All five new strict sharing flows passed without compatibility exceptions. The exact commands,
identities, earlier failed attempts and sanitized logs are recorded in the
[coverage outcome](../superpowers/plans/2026-10-25-calendar-sharing-client-coverage-outcome.md).
Native/physical client acceptance and GitHub Actions results remain separate evidence.

On upstream 1.0.1 (the upgrade's Task 8, recorded in its
[outcome note](../superpowers/plans/2026-10-27-stalwart-1-upgrade-outcome.md)):

- `testAlarm`, `testTodoDatesearch` and `testRecurringDateWithExceptionSearch` pass in both modes,
  so their strict xfails were removed and they are ordinary required passes.
- The sharing flow's If-Match race uses live per-principal properties: the owner's `displayname`
  and the grantee's `calendar-description`.
- Two ordinary-account records (below): the delegation flow is a strict xfail, and
  `testSearchEvent` a non-strict one. Both stay required passes for key accounts.

From the 1.2.3 upgrade (calendar colour per principal), `calendar-color` is a live per-principal
property: on a key calendar each principal's colour is sealed in that principal's own personal
bundle. The sharing flow asserts that the grantee's colour leaves the owner's unchanged, and races
the colour for owner and grantee as it races the other live properties: a colour PROPPATCH changes
that principal's ETag, a stale-If-Match colour PROPPATCH answers 412, a fresh one 207, and each
principal then reads its own last colour, not the other's.

A colour or order set over CalDAV under `0.4.0-beta.1` was a dead property, and a key calendar's
copy stays in its sealed dead-property container after the upgrade (project owner's decision of
2026-12-13, matching upstream; the old value is not migrated). The harness requests the live
property explicitly, which returns the live per-principal value. `allprop` still
returns the old value, `allprop` with `include` can return both values, `propname` lists the
property's name with an empty value (it cannot return a value), and no client can remove it
until the calendar is deleted. Under `0.4.0-beta.1` it was one shared value, so nothing new is
exposed.

## Compatibility findings

The policy below is based on the pinned source and unmasked diagnostics against the fresh worktree
product. On the 0.16 base, both modes reproduced six failures, 64 passes, and two skips before the
policy. The shared records apply identically in both account modes; the last two rows are
ordinary-account (plain mode) records only. These are compatibility limits, not successful
product assertions or native-client acceptance.

| Test/feature | Recorded behavior and boundary | Evidence at the client pin |
| --- | --- | --- |
| `create-calendar.auto=true` | Querying a nonexistent calendar can auto-create it; the test's optional NotFound expectation does not apply. This is an upstream server behavior hint. | `testCreateDeleteCalendar`, line 2049, and upstream `stalwart` hint; diagnostic did not raise NotFound. |
| `get-current-user-principal.has-calendar=true` | Exercise the default-calendar assertion instead of accepting the library's default skip. The fixture has a readable default calendar. | `testGetDefaultCalendar`; strict invitations use the default calendar. |
| `scheduling.auto-schedule=true` | A local invitation creates an attendee event after authenticated polling. Mandatory strict flows assert acceptance, cancellation, and delegation beyond the upstream early return. | `_TestSchedulingBase.testInviteAndRespond`; accepted invitations design sections 6 and 6.6. |
| `scheduling.mailbox.inbox-delivery=true` | Local iTIP request history is readable in the inbox after import. This says nothing about external iMIP. | Strict flow requires matching UID and METHOD:REQUEST history; design section 6.6. |
| `testCheckCompatibility` (skip) | The optional separately released server checker is intentionally omitted upstream because its probes do not match the pinned feature matrix. | `pyproject.toml` test dependencies and `test_caldav.py:1634-1645`. |
| `testPrincipals` (strict xfail) | The upstream test calls deprecated `DAVClient.principals()`, which emits DeprecationWarning under upstream's warnings-as-errors configuration before principal search executes. This is an upstream client-test defect. | `test_caldav.py:2017`, `davclient.py:415`, `pyproject.toml` warning policy. |
| `testRecurringDateSearch` (strict xfail) | Client expansion passes; explicit server expansion retains the original all-day DTSTART year instead of the searched anniversary year. | `test_caldav.py:4391`; diagnostic expected one `DTSTART;VALUE=DATE:2026`, found zero. |
| `testAlarm`, `testTodoDatesearch`, `testRecurringDateWithExceptionSearch` (pass) | Strict xfails on the 0.16 base (alarm-range search, a VTODO date query, server expansion of an exception). They pass on 1.0.1 in both modes, so their records were removed. | Task 8 runs; no single 1.0.1 changelog entry names them. |
| `testSearchEvent` (non-strict xfail, plain only) | 1.0 indexes an ordinary account's calendar text asynchronously; a text search right after a PUT can miss. The test recreates its calendar, PUTs three events and searches their summaries at once, so it passes or fails on that race. It may pass; a failure is accepted only at one of the four summary-search assertions. A per-test retry was tried first and failed all three attempts, since each attempt recreates the calendar and searches right after its PUTs. Key accounts search in memory and stay a required pass. | `test_caldav.py:2793`, `2804`, `2810`, `2815`; 3 of 20 immediate text searches found a new event, 20 of 20 within 5 s. |
| `flows/test_delegation_and_organizer_mediated_status` (strict xfail, plain only) | 1.0 refuses a delegator-forwarded REQUEST (sender must be the organizer): its attendee path sends the delegate's REQUEST from the delegator, and its own iTIP ingest refuses it, so Carol is never invited. Key accounts invite the delegate through the organizer-side drain and stay a required pass. If 1.0's behaviour changes, the unexpected pass fails CI. | Carol's poll at `tests/caldav_client/test_flows.py:164` fails in `poll_event` at `:67`; server log `calendar.itip-message-error` "Sender is not the organizer". |

Every xfail is constrained to the observed call-phase exception type (`AssertionError`,
`DeprecationWarning`, or `Failed`, pytest's own failure) and deepest source file/line, after
pytest's hidden frames are left out as its report does; a record may also name that frame's
caller (`via`). Setup and teardown failures always fail. An expected call failure followed by a
teardown failure still fails. Xfails are strict: an unexpected pass fails CI and requires
revisiting the record. The one exception is a record marked `"strict": false`, which may also
pass. A record may list several lines (`lines`) where one race fails at more than one
assertion. Other failures remain failures. A
mandatory strict flow can be listed only as a strict xfail, never as a skip or a non-strict
xfail, and the complete test/report manifest remains required. In particular, recurring exception
client behavior, key-account Carol-before-Alice absence, and Bob's unchanged delegate status/inbox
before an organizer update have no waivers.
