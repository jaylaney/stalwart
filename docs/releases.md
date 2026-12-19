# Fork release policy

This fork releases independently of Stalwart. Its public version describes the fork's
compatibility and changes; the upstream release and commit are recorded separately.

## Version numbers

Start the independent release sequence at `0.1.0`. Existing design milestones named
"release 1", "release 2", and so on are development milestones, not public version numbers.

- Before `1.0.0`, increment the patch for compatible fixes and the minor for features or
  breaking changes. Document every breaking change explicitly, even during development.
- Release `1.0.0` when the fork commits to a stable compatibility contract.
- From `1.0.0`, follow [Semantic Versioning](https://semver.org/): patch for compatible fixes,
  minor for compatible features, and major for breaking changes.
- Use prerelease versions such as `0.2.0-beta.1` and `0.2.0-rc.1` for previews.
- Never replace a published version's contents or move its release tag. Ship a new version
  for a correction.

Choose the next fork version from the combined effect of fork and upstream changes on users.
Merging an upstream release does not automatically determine the fork's next version.
Several fork releases may share one upstream base.

Do not use an upstream version with a suffix such as `0.16.26-za.1` as the fork's release
sequence: SemVer treats it as a prerelease of upstream `0.16.26`. Build metadata after `+`
does not affect version ordering and must not be used to distinguish successive releases.

## Tags and provenance

Use `fork-v0.1.0` for the first release tag and the same `fork-v` prefix for subsequent
releases, including previews such as `fork-v0.2.0-beta.1`. This distinguishes fork release
tags from upstream's `v0.16.26` tags. If a product-specific prefix replaces `fork-v`, update
this policy and release tooling together before using it; retain published tags.

Every release entry in [the fork changelog](../CHANGELOG-fork.md) and its published release
notes must record:

- Fork version, tag, and release date.
- Exact fork source commit used for the release.
- Upstream release tag and its exact commit, identifying the latest fully integrated base.
- Any additional upstream backports, with their source commits; they do not imply that the
  whole later upstream release is included.
- User-visible changes, upgrade instructions, compatibility limits, and verification results.

Version output should identify the fork version, upstream base, and fork source commit so an
operator can identify a running build. Keep the upstream base distinct from the fork version.

## Compatibility and data upgrades

The compatibility contract covers public APIs, configuration, supported client behavior,
and supported upgrades of existing stored data. Release notes must identify affected users,
required operator actions, and any changes to those contracts.

Document supported source versions for an upgrade, backup requirements, migration effects,
and whether rollback is supported. Do not infer rollback safety from a version number or
promise that an older binary can read data written by a newer one. Storage and encrypted
format versions remain separate from the public release number; preserve the repository's
stored-layout and versioned-reader requirements.

## Changelogs

[CHANGELOG-fork.md](../CHANGELOG-fork.md) records fork releases, newest first, with an
`Unreleased` section for pending changes. At release time, create a dated version entry with
the provenance and upgrade information above. An upstream merge entry should summarize its
effect on fork users and reference the upstream release notes.

Preserve the inherited [CHANGELOG.md](../CHANGELOG.md) as upstream history. Continue taking
its upstream updates during merges; do not insert fork release entries there.

## Release checklist

- Choose the version and finalize its changelog entry, provenance, and upgrade/rollback notes.
- Check the candidate's package versions, version output, tag handling, artifact names, and
  release-note generation against this policy.
- Run the applicable release qualification in
  [the developer guide](README-dev.md), including the upstream merge checks
  when relevant. Record exact commands, results, and outstanding gates for the candidate.
- Record automated results separately from native client verification in
  [the manual checklist](zero-access/manual-checklist.md). Passing automated tests alone does
  not establish native client behavior or untested store/cluster configurations.
- Build shipping artifacts without `test_mode` or enterprise features, using the documented
  product configuration. Identify the source commit and artifact checksums in the release.
- Publish the immutable release tag, notes, and artifacts only after the applicable gates
  pass and publication is authorized. Keep previews marked as prereleases.

## Release implementation

### Published releases

The first preview is `0.1.0-beta.1`, tagged `fork-v0.1.0-beta.1` and titled
`release-0.1.0-beta-1`, on upstream `v0.16.26`; `0.1.1-beta.1` (tag `fork-v0.1.1-beta.1`)
followed on upstream `v0.16.27`. `0.2.0-beta.1` (tag `fork-v0.2.0-beta.1`) moved the fork to
upstream `v1.0.1` on fresh stores: upstream 1.0 cannot open a store written by upstream 0.16 or
by the fork's `0.1.x` releases, and the fork adds no conversion or legacy reader, so an
installation moved by provisioning a fresh store and setting its key accounts up again, keeping
the old store and the `0.1.x` binary for rollback. `0.3.0-beta.1` (tag `fork-v0.3.0-beta.1`)
added release 5 (invitations by email) on the same upstream `v1.0.1`; an in-place upgrade from
`0.2.0-beta.1` was expected to work but no automated test covered it. Each was published as a
GitHub prerelease, and each exact-source Linux product build ran from its tag through
`product-build.yml`. Their tags and artifacts remain immutable, and results from one release's
base are not evidence for another. Gates still pending from them: native client verification
(no results recorded for any release), the release 5 real-provider round (the Gmail,
Outlook.com and iCloud section of the [manual checklist](zero-access/manual-checklist.md)), and
the clean-context whole-branch review carried over from `0.2.0-beta.1`.

`fork-release.toml` is the fork identity source: it records the fork version and upstream base
tag/full commit. The shipping `stalwart` package version must match it.

### Candidate `0.5.0-beta.1`

The next prerelease, `0.5.0-beta.1` (tag `fork-v0.5.0-beta.1` on publication), is a candidate and
not yet published. It integrates upstream Stalwart `v1.2.3`
(`a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e`), merged through the `v1.1.1` checkpoint. Internal
upstream crate versions and numeric compatibility checks follow `1.2.3`; the fork-owned `vault`
crate retains `0.16.25`.

It is the fork's first release that supports a direct in-place upgrade of existing data. The
supported source is a store written by `0.4.0-beta.1`, OSS edition, on a single RocksDB node.
Earlier releases, the enterprise edition, other store backends and clusters are not supported
sources; each would need its own evidence. The store schema version is unchanged, and no stored
struct layout changes. Two conversions run on the upgraded store: a legacy vacation response is
converted at one startup under `STALWART_CONVERT_LEGACY_VACATION` (`check` on a restored copy,
then `apply` on the first start that serves mail, with every other node stopped), and each key
account's search index is rebuilt at its first keyed mail request, after which its clients resync
once. Ordinary accounts' existing mail is reindexed by the operator's per-account task, with
traffic held until the index queue is drained (the queue query answers `total` 0 and a direct read of
each reindexed account's Email partition answers `notFound`) and the search for a term recorded before
the snapshot returns its recorded old message. A previously answered sender can get at most one
more vacation reply across the conversion. The [fork changelog](../CHANGELOG-fork.md) holds the
procedures, the other operator actions (default-role permissions, rules 3.0.5, relay
credentials, resource accounts) and the changes to authentication and sessions.

Back up before the upgrade: stop the server, take a complete snapshot of the database, blob store
and configuration, and wait for it to complete before any start of the candidate, recovery mode
included, since a start can write registry defaults. Hold outbound delivery as well as inbound mail
and client traffic: allow the outbound queue a short drain and record the remaining depth, then
block and verify outbound SMTP and other external deliveries such as push before the stop, and
keep the block until the explicit decision to reopen. The candidate's first normal start runs the
outbound queue, so a message waiting for a retry in the snapshot can leave during verification,
and a restore would let `0.4.0-beta.1` deliver it again (the vacation `check` start and recovery
mode do not start the queue). Before the stop, record the id of a message in an operator-owned
ordinary account and a distinctive term from it (one word, for example a label of the sender's
domain); after the reindex, `Email/query` with a `from` filter of the term must return that id before
traffic reopens, and a mismatch is a failed verification. If the queue's listing is empty but a direct
read keeps reporting queued items for a partition, submit that account's reindex task again. Once the
candidate has started, rollback means restoring that snapshot together with the matching
`0.4.0-beta.1` binary and configuration, and loses every write since; the shared schema marker
cannot detect a downgrade, so running the older binary on the upgraded store is not a rollback.
If a delivery left the server after the snapshot, reconcile it before restoring. After real
writes have been acknowledged, prefer a forward fix, and decide explicitly on any loss before a
restore.

The two-binary upgrade test on Linux passed on the candidate `baa0b5ca3` (`test.yml` run
49336304431, attempt 3; the two earlier attempts failed in the harness, filed as #143): the
`0.4.0-beta.1` artifact wrote a seeded store and the candidate opened it. It covers a
`0.4.0-beta.1` OSS store on a single RocksDB node, as tested; native clients, other backends,
clusters and a real deployed store are not verified. Its other pending gates are those carried
over from `0.4.0-beta.1` below. It stays a prerelease until its
applicable gates pass.

### Prerelease `0.4.0-beta.1`

The previous prerelease is `0.4.0-beta.1` (tag `fork-v0.4.0-beta.1`, titled
`release-0.4.0-beta-1`, published 2026-11-22). It integrates upstream Stalwart `v1.0.3`
(`8b32686532d34623e9ce8e1237cf2bed9554af38`) and adds release 7 (mail search and threads for
key accounts) and release 6 (JMAP calendars and browser sign-in for key accounts). Internal
upstream crate versions and numeric compatibility checks follow `1.0.3`; the fork-owned `vault`
crate retains `0.16.25`.

Qualification covers fresh stores only. The store schema version is unchanged from
`0.3.0-beta.1` and releases 6 and 7 change no stored layout, so a store carried over from
`0.3.0-beta.1` is expected to open, but no automated test covers that upgrade. The database,
blob store and configuration are backed up first; rollback restores that backup, without the
writes made after the upgrade, and no claim is made that an older binary reads data this one
has written (a binary built before release 6 cannot read a shared calendar whose personal bundle
holds a JMAP `color` preference). A carried-over store needs upstream's operator actions
(per-account encryption at rest selected again, with each account's `encryptOnAppend` set
again only where `0.3.0-beta.1` encrypted appends, its server-wide `Email.encryptOnAppend` and
the account's flag both on, and `allowSpamTraining` where it was on; server-wide encryption at
rest disabled again where it was off, since the new `atRestEnable` is on by default; and
`STALWART_UPDATE_ROLE_PERMISSIONS=true` for one start); each key account's search index is rebuilt at its first keyed mail request (an
IMAP session or an HTTP JMAP mail request holding its keys), and key accounts' existing OAuth
tokens are refused once. Moving from `0.1.x` remains a fresh-store rebuild.

This prerelease uses public upstream and fork tests for qualification and adds no private-test
dependency. Its exact-source Linux product build runs from the tag through `product-build.yml`,
and the published release notes record its verification. Its pending gates are native client
verification (the manual checklist, its release 6 and release 7 sections included, and the
release 6 reference client's checklist), the release 5 real-provider round and the
clean-context whole-branch review carried over from `0.2.0-beta.1`. Release 7's search sizing
defaults are provisional, and its networked-store timing, multi-node and remaining mutation
checks are open. SQL and FoundationDB backends, clusters, other platforms and the external
protocol suites are not qualified. It stays a prerelease until its applicable gates pass; the
[fork changelog](../CHANGELOG-fork.md) records its automated results, operator actions and
known limits.

### Product verification and artifacts

`scripts/release/verify_product.py` checks the upstream pin as well as the binary: the pinned
tag must name `upstream_commit` (from a local tag, or from `PINNED_UPSTREAM_TAGS` when the
checkout has none), that commit must be an ancestor of the source (a shallow clone is
refused), no later known upstream release may be in the source's history, and the tag's
version must equal the internal crates' package version (`crates/common/Cargo.toml`), so a
pin left unchanged after a merge is refused even when no later tag is known. Each upstream
merge adds its tag to `PINNED_UPSTREAM_TAGS`; `product-build.yml` checks out the full history
(`fetch-depth: 0`) for the ancestry checks.

The build generates the operator identity used by `--version`, help, startup logs and console.
It includes the full fork source commit and clean/dirty checkout state. In a source archive
without its own Git checkout it reports `unknown`; a distributor can explicitly supply
`STALWART_BUILD_SOURCE_COMMIT` as a full hexadecimal commit, which is labelled `provided`.
A supplied value that conflicts with checkout HEAD is refused. Official artifacts require a
clean Git checkout, and must not use unknown/provided provenance.

`.github/workflows/product-build.yml` builds the shipping Linux x86_64 GNU binary, either
from a `fork-v*.*.*` tag or a manually selected ref. It validates the actual binary's
`--version` and help against the checked-out commit, the shipping manifest and release
metadata. For tag builds it also requires the exact `fork-v<version>` tag. The release
validator requires Python 3.11 or later; it removes `CONFIG_PATH` when invoking the binary.

Each Actions artifact contains `stalwart`, `stalwart.provenance.json` and `stalwart.sha256`.
The checksum file covers both the binary and provenance file; the workflow attests both.
Provenance records the fork/upstream/source identity, target, shipping feature configuration,
CPU baseline, build host and highest referenced GLIBC symbol version. Preserve those records
when packaging the GitHub prerelease. Actions ZIP downloads do not preserve executable bits;
restore `chmod +x stalwart` before packaging. A versioned tar archive may contain the binary,
its checksum and provenance; publish a separate archive checksum. The attestation covers the
raw binary and provenance file, not a subsequently created tar archive. Extract the archive
before running `./stalwart --version` or installing the binary. The workflow only uploads
build artifacts; it does not create or publish GitHub releases. The disabled inherited CI
release jobs are not the fork publication route.

This GNU/Linux build uses `x86-64-v2` from `.cargo/config.toml`; it is not a musl/static build
or a promise of compatibility with every x86_64 distribution. Check the actual artifact's
GLIBC requirement and runtime dependencies before installation. The build-host libc version
is provenance, not a substitute for testing on the deployment system.

Release source identity is resolved after the preparation commit exists. Changelog entries
name the immutable release tag; published notes and the shipped provenance file record its
full commit. This avoids embedding a self-referential commit hash in the changelog commit.

For each preview, the final release notes must state exactly which automated gates ran and
which native/client/store/cluster gates remain pending. The
[manual checklist](zero-access/manual-checklist.md) is a procedure, not evidence that those
clients passed. A preview with pending native gates
must remain a prerelease and must not claim general client or production qualification.
