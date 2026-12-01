# chore-0002 — Docs: Ship without Gaia; Phase 5 is Release

- **Type:** chore | **Risk:** low | **Priority:** p2
- **Coder:** claude-code/opus-5-5 | **Date:** 2026-12-01
- **Plan:** .metis/plans/phase-0-plan.md Workstream 0.9: Release pipeline and install script (the nearest section, as for chore-0001; this slice changes documents only)

This brief was written for the coder by the operating session on the
Human's instruction (2026-12-01). Follow it. The coder may amend
`owned_paths` where another current document states the old plan, and
fills in the Report.

## Goal

Gaia is no longer developed (its README says so from 2026-12-01). The
Human is building Ship out next and asked for one small slice that takes
Gaia out of Ship's current documents ("add small slice": Phase 5
retitled, Gaia mentions trimmed). Documents only: no code, script,
workflow, fixture or behaviour changes.

## Architectural context

- `OVERVIEW.md` is the source; the "Project Overview" part of `AGENTS.md`
  is generated from it (`metis surface generate`). Edit `OVERVIEW.md`,
  then regenerate; do not hand-edit the generated part.
- ADR-0004 ("independent of Gaia and Metis") already makes Ship stand
  alone, so nothing Ship does changes. ADRs are a record and stay as
  written.
- `scripts/install.sh`, `scripts/install-selftest.sh` and
  `scripts/release-guard.sh` are shared with Gaia's repository and keep
  their Gaia branch and comments: they are release machinery, not
  documents, and are out of scope.

## What to change

The wording below is the operating session's, not the Human's; keep the
meaning, improve the sentences if they read badly in place.

| Where | Now | After |
|---|---|---|
| `OVERVIEW.md` "third tool in a family" paragraph | Metis, Gaia, Ship as a family; seams "the other two will use" | Ship stands alone. Metis plans and reviews the work that Ship runs; an agent session or a script drives Ship through the versioned JSON CLI contract (ADR-0004). Ship never needs Metis. No mention of Gaia. Keep the references to ADR-0003 and ADR-0004, without "the same network model as Gaia" |
| `OVERVIEW.md` users line | "…and deployments shown in Gaia, second" | "Several machines (independent Ship hosts), second" |
| `OVERVIEW.md` external systems table | a Gaia row | row removed |
| `OVERVIEW.md` out-of-scope list | "Importing Gaia or Metis code, or requiring either to be installed" | "Importing Metis code, or requiring Metis to be installed" |
| `OVERVIEW.md` constraints | "no tailnet, no Gaia and no Metis present" | "no tailnet and no Metis present" |
| `OVERVIEW.md` Phase 5 | "Gaia and Release": contract frozen at v1 "and consumed by Gaia's adapter (Gaia ADR-0013)" | "Release": `ship … -o json` contract frozen at v1, installers, operator docs, threat model document, upgrade path, v1.0 |
| `OVERVIEW.md` security note | "A Gaia session can call `ship push` exactly when the OS user running that Gaia node is in the `ship` group. Gaia does not sandbox sessions…" | the same rule for any coding-agent session: it can call `ship push` exactly when its OS user is in the `ship` group; nothing sandboxes such a session, so group membership is the only gate (ADR-0004) |
| `OVERVIEW.md` JSON contract heading | "provided to Gaia and scripts" | "provided to scripts and agent sessions" |
| `AGENTS.md` | generated copy of the above | regenerated |
| `README.md` | "It is the installer Gaia uses too." | sentence removed; the paragraph still reads |
| `docs/release.md` | "The script is the one Gaia uses: the two copies differ in their `APP` line only, as do the release file names (…)" | says only what the release file names are |
| `docs/contracts/cli-json.md` | "What scripts and Gaia may depend on"; "to fix the shapes Gaia's adapter is planned against" | "What scripts and agent sessions may depend on"; "to fix the shapes before the code" |

Any other mention of Gaia in a **current** document (not an ADR, not a
brief or run log of finished work, not `docs/archive/`, not the three
scripts) gets the same treatment; add the file to `owned_paths` first.

## Declared file scope

- **owned_paths:**
  - OVERVIEW.md
  - AGENTS.md
  - README.md
  - docs/release.md
  - docs/contracts/cli-json.md
- **read_only_paths:** everything else

## Definition of Done

1. `grep -rIil gaia` over the repository lists only: `.metis/adr/`,
   `.metis/briefs/` and `.metis/runs/` of finished work, this brief,
   `docs/archive/` if it has any, and the three scripts named above.
2. `OVERVIEW.md` Phase 5 is "Release" and its text names no consumer.
3. The generated part of `AGENTS.md` matches `OVERVIEW.md`
   (`metis surface generate` leaves no diff afterwards).
4. No file outside `owned_paths` changed; no ADR changed.
5. `metis verify` passes. If a test or check reads one of these documents
   and fails, say which in the Report and fix the document, not the test.

## Test plan

No new tests: documents only. The grep in item 1 and `metis verify` are
the checks; paste both results in the Report.

## Out-of-scope touches

- `.metis/surface.hash`: rewritten by `metis surface generate` when
  `AGENTS.md` was regenerated (DoD item 3). Generated, not hand-edited.

## Report

Files changed: `OVERVIEW.md`, `AGENTS.md` (regenerated), `README.md`,
`docs/release.md`, `docs/contracts/cli-json.md`, and `.metis/surface.hash`
(see Out-of-scope touches). No other current document mentioned Gaia, so
`owned_paths` is unchanged. No ADR, script or code changed.

`grep -rIil gaia . --exclude-dir=.git --exclude-dir=target --exclude-dir=node_modules`:

```
.metis/slices.yaml
.metis/adr/0012-open-source-distribution.md
.metis/adr/0003-network-model.md
.metis/adr/0004-independent-of-gaia-and-metis.md
.metis/adr/0002-rust-single-binary-sqlite.md
.metis/adr/0009-config-and-secrets.md
.metis/briefs/chore-0001.md
.metis/briefs/chore-0002.md
scripts/release-guard.sh
scripts/install-selftest.sh
scripts/install.sh
```

`.metis/slices.yaml` is the ledger: its only hit is this slice's own
title ("Docs: Ship without Gaia; …"), left as is.

`metis verify --post`: see the run log `.metis/runs/chore-0002/`.

