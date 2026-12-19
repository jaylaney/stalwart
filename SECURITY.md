# Security policy

This repository is a personal fork of Stalwart that adds zero-access
(encrypted-at-rest) calendar accounts. Its releases so far are prereleases,
listed in [`CHANGELOG-fork.md`](CHANGELOG-fork.md); none is a supported
version, and a fix ships in a new release, as
[`docs/releases.md`](docs/releases.md) describes.

## Reporting a vulnerability

Report vulnerabilities privately through GitHub: open the repository's
**Security** tab and choose **Report a vulnerability**
(<https://github.com/jaylaney/stalwart/security/advisories/new>). Please do
not open a public issue.

Reports about the fork's zero-access code are in scope: the `vault` crate,
the `/api/vault` endpoints, sealing, key-account gating and the related
tests. A vulnerability in code this fork inherits unchanged from upstream
Stalwart should be reported to Stalwart Labs through their own process at
<https://stalw.art>; this fork does not forward reports upstream.

There is no bug bounty.
