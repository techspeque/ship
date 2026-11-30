# Releases

`.github/workflows/release.yml` builds, signs and publishes a release when
a `v*` tag is pushed (ADR-0012 rule 2). Nothing is signed with a key of our
own: every file is signed by Sigstore cosign, keyless, with the release
workflow's GitHub OIDC identity at that tag.

## Cutting a release

A release is cut in two steps, a candidate and then the release, from the
same commit:

1. Set `version` in `[workspace.package]` of `Cargo.toml` (and
   `web/package.json`) to the version being released, `X.Y.Z` with no
   suffix, commit, and merge to `main` through the usual review.
2. Tag that commit `vX.Y.Z-rc.1` and push the tag. The workflow publishes
   a GitHub pre-release, and its binaries report `X.Y.Z-rc.1`. The phase
   gate runs on that candidate. A fix means a new commit and `-rc.2`.
   When the gate passes, tag the same commit `vX.Y.Z` and push the tag:
   that is the release, and it becomes the latest. The first job
   (`scripts/release-guard.sh`) refuses a tag whose version differs from
   the workspace version, and a release tag on a commit no candidate of
   that version was cut from. The release is a rebuild of the candidate's
   commit, not the same files: the binary carries its version.
3. The workflow:
   - builds `web/dist` once and embeds it in every binary
     (`SHIP_REQUIRE_UI=1`);
   - builds `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`
     natively on amd64 and arm64 runners (static binaries), and
     `x86_64-apple-darwin` and `aarch64-apple-darwin` on a macOS runner;
   - checks each Linux binary: statically linked, `ship --version` inside a
     `busybox` container with no network, and
     `scripts/no-network-smoke.sh` (every root-free Phase 0 command under
     `strace`, failing on any connection to an IP address);
   - writes `ship-<tag>.spdx.json` (Syft, from `Cargo.lock` and
     `web/package-lock.json`) and `SHA256SUMS`;
   - signs each archive, the SBOM and `SHA256SUMS` with cosign;
   - runs `scripts/install.sh` against the signed files with real cosign
     (must install) and against two tampered copies (must refuse);
   - publishes it all with `install.sh`: a candidate as a GitHub
     pre-release, a release as the latest release;
   - installs what it published with the documented command.

The same workflow runs what CI leaves to the release, and publishes
nothing if one fails: the workspace tests on the musl target and the
installer's self-test on macOS. The unpacker fuzz run (five minutes) is
`.github/workflows/fuzz.yml`, weekly and on demand, not part of a release.

`workflow_dispatch` (Actions → release → Run workflow) is a dry run: it
builds, checks and writes the SBOM and checksums, and stops before signing
and publishing.

## Release files

| File | What |
|---|---|
| `ship-<tag>-linux-amd64.tar.gz` | static binary, `LICENSE`, `README.md` |
| `ship-<tag>-linux-arm64.tar.gz` | static binary, `LICENSE`, `README.md` |
| `ship-<tag>-darwin-amd64.tar.gz` | client binary, `LICENSE`, `README.md` |
| `ship-<tag>-darwin-arm64.tar.gz` | client binary, `LICENSE`, `README.md` |
| `ship-<tag>.spdx.json` | SBOM (SPDX JSON) |
| `SHA256SUMS` | SHA-256 of the four archives and the SBOM |
| `<file>.sigstore.json` | cosign bundle for each archive, the SBOM and `SHA256SUMS` |
| `install.sh` | the verifying installer |

## Verifying by hand

With cosign 2.4 or later, for tag `v0.0.1` on linux amd64:

```sh
tag=v0.0.1
cosign verify-blob \
  --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/techspeque/ship/.github/workflows/release.yml@refs/tags/$tag" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS     # macOS: shasum -a 256 --ignore-missing -c SHA256SUMS
tar -xzf "ship-$tag-linux-amd64.tar.gz"
```

The identity pins both the workflow file and the tag: a signature made by
any other workflow, branch or repository does not verify.

## install.sh

`sh install.sh [--version vX.Y.Z] [--prefix DIR] [--from DIR]`

The script is the one Gaia uses: the two copies differ in their `APP` line
only, as do the release file names (`<app>-<tag>-<os>-<arch>.tar.gz`,
`SHA256SUMS`).

- Refuses (exit 1, nothing installed) when cosign is missing, when a
  signature does not verify, when the archive is not listed exactly once in
  `SHA256SUMS`, or when its SHA-256 differs.
- Works on copies in a fresh temporary directory, so what it verifies is
  what it installs.
- Installs to `~/.local/bin`, or `/usr/local/bin` when run as root, unless
  `--prefix` says otherwise. Runs as the invoking user; `sudo` is used for
  the final copy only, and only when the prefix is not writable.
- Without `--version` it installs the latest release, never a candidate.
- `--from DIR` installs from release files already on disk (for hosts that
  cannot reach GitHub); it needs `--version`.

`scripts/install-selftest.sh` checks these refusals against a fake release
and a stub cosign: in CI on Linux, in the release workflow on macOS.

## Dependency audit

The CI job `verify` (see `CONTRIBUTING.md`) runs the audit on every pull
request to `main` that changes more than documents, not only at release
time. A release tag is cut from a commit whose CI is green.
