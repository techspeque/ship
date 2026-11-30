# chore-0001 — CI on pull requests to main only; docs-only changes skipped; fuzz weekly

- **Type:** chore | **Risk:** low | **Priority:** p1
- **Coder:** claude-code/opus-5-5 | **Date:** 2026-11-30
- **Plan:** .metis/plans/phase-0-plan.md Workstream 0.9: Release pipeline and install script

This brief was written for the coder by the operating session on the
Human's instruction (2026-11-30). Follow it. The coder may amend
`owned_paths` where a document or test turns out to state the old
behaviour, and fills in the Report. The same change is made in Gaia (its own chore-0001),
so keep the two workflows alike where they can be.

## Goal

Fewer workflow runs, decided by the Human on 2026-11-30 because CI on
every push and again after every merge was slowing the work down. macOS
stays: no macOS job or build is removed or changed.

## What is decided

| Area | Before | After |
|---|---|---|
| CI trigger | every push to `main`, `feature/**`, `fix/**` | pull requests to `main` only |
| Changes to documents only | full CI | no CI run |
| After a merge to `main` | full CI again | nothing; the release workflow checks the tagged commit |
| Unpacker fuzz run (5 minutes) | every candidate, release and dry run | weekly, in its own workflow |
| Tests on the musl target | every candidate, release and dry run | unchanged |
| Release candidates and releases | unchanged | unchanged, macOS jobs included |

Details:

- `ci.yml` runs on `pull_request` with `branches: [main]` and on nothing
  else: no `push` trigger, so nothing runs on a work branch without a
  pull request and nothing runs on `main` after a merge. The concurrency
  group is per pull request, cancelling a superseded run.
- "Documents only" is `paths-ignore` on that trigger: `.metis/**` and
  Markdown files. **Exception, to be found by the coder:** a document a
  test or check reads must still trigger CI. List which tests and checks
  read which documents, leave those documents out of `paths-ignore`, and
  say in the Report what is ignored and what is not, and why.
- The jobs themselves, their names and their steps do not change.
- The fuzz job moves, as it is, out of `release.yml` into a new
  `.github/workflows/fuzz.yml` with a weekly `schedule` and
  `workflow_dispatch`. `publish` no longer needs it. A failing weekly run
  is visible as a failed workflow; nothing else is built on it here.
- `release.yml`'s triggers, guard, builds, macOS jobs, signing and
  publishing are unchanged apart from the fuzz job leaving.
- Documents that say "on every push" (README platform table,
  CONTRIBUTING, the release document) say what is true now. If an ADR
  rule states the old behaviour, amend its text and mark it "Amended by
  the Human on 2026-11-30", as the earlier amendments in ADR-0012 do; do
  not change what any other rule requires.

## Declared file scope

- **owned_paths:**
  - .github/workflows/ci.yml
  - .github/workflows/release.yml
  - .github/workflows/fuzz.yml
  - README.md
  - CONTRIBUTING.md
  - docs/release.md
  - .metis/adr/0001-single-host-docker-compose.md
  - .metis/adr/0012-open-source-distribution.md
- **read_only_paths:** everything else

No product code changes. A test that asserts the old triggers is updated
with them; add its file to `owned_paths` first.

## Definition of Done

1. `ci.yml` triggers on pull requests to `main` only, ignoring
   document-only changes as above, with the exception list justified.
2. No run on a push to any branch, `main` included.
2a. The fuzz job runs weekly and on dispatch from `fuzz.yml`, is gone
   from `release.yml`, and the musl tests are still in `release.yml`.
3. Every macOS job and build that exists today still exists, unchanged.
4. The documents state the new behaviour; nothing still says "every push".
5. Workflow files are valid: checked with `actionlint` if it is
   installed, otherwise by a YAML parse and a careful read, and the
   Report says which.
6. `make verify` passes.

## Test plan

Workflows cannot run before the merge. The evidence is: the YAML is
valid; the trigger block is quoted in the Report; and after this slice's
own pull request is opened the operating session confirms one CI run
started for it and none for the branch push.

## Out-of-scope touches

None yet.

## Report

**Files changed:** `.github/workflows/ci.yml`, `.github/workflows/release.yml`,
`.github/workflows/fuzz.yml` (new), `README.md`, `CONTRIBUTING.md`,
`docs/release.md`. ADR-0001 and ADR-0012 not changed: no rule in either
states the old trigger behaviour (ADR-0012 rules 1, 5, 6 say only "CI").

**Trigger block (`ci.yml`):**

```yaml
on:
  pull_request:
    branches: [main]
    paths-ignore:
      - '.metis/**'
      - '**.md'

concurrency:
  group: ci-${{ github.event.pull_request.number }}
  cancel-in-progress: true
```

No `push` trigger, so no run on any branch push, `main` included. Jobs,
names and steps unchanged.

**paths-ignore — what is ignored and why.** Searched every tracked file
outside `*.md` and `.metis/**` for reads of documents (`include_str!`,
`read_to_string`, `readFileSync`, `?raw`, `CARGO_MANIFEST_DIR`, `README`,
`.md`, `docs/`, `.metis/`, manifest `readme` fields). Result: no test or
check in `ci.yml` reads a repository document. The hits are comments
(`docs/contracts/cli-json.md`, `docs/secrets.md`, `docs/service.md`),
tests that write their own `README.md` into a temp tree
(`ship-source/tests/pack.rs`, `unpack.rs`, `ship-core/src/deploy.rs`), and
`include_str!` of JSON/JSONL fixtures, SQL migrations, `Cargo.toml` and
`fake-docker.sh`, none of which is ignored. The only document a workflow
reads is `README.md`, packaged by `release.yml`, which runs on tags and is
unaffected. `.metis/**` holds only Markdown in git. So the exception list
is empty: all of `.metis/**` and `**.md` are ignored.

**Fuzz:** the `fuzz` job moved unchanged into `fuzz.yml` (`schedule`
Mondays 04:00 UTC, `workflow_dispatch`); removed from `release.yml` and
from `publish.needs`. `musl` and `macos` jobs and the four-target build
matrix (both macOS targets) in `release.yml` are unchanged.

**Validation:** `actionlint` is not installed, so Definition of Done item 5
was met by a YAML parse plus a careful read. The parse was run by the
operating session at `9bf3dd6` (command and output in the section below):
`ruby -ryaml` `YAML.load_file` on all three workflows, all `ok`. The
workflow files have not changed since then (`git diff --stat 9bf3dd6 HEAD
-- .github/workflows` is empty). The coder's careful read of the diff
covered indentation, keys, the `needs` list and that no `fuzz` reference
is left dangling.

**Note for the Human:** if `ci` jobs are required status checks on
`main`, a documents-only pull request will show them as pending, since
`paths-ignore` skips the whole workflow.

**Verify:** see `metis verify --post` below.

### Workflow validation, run by the operating session (2026-11-30, for f-071)

The coder session was not permitted to run a YAML parser and `actionlint`
is not installed, so the operating session ran the parse on this branch
at `9bf3dd6`:

```
for f in .github/workflows/*.yml; do ruby -ryaml -e 'd=YAML.load_file(ARGV[0]); ...' $f; done
ci.yml: ok, on={"pull_request"=>{"branches"=>["main"], "paths-ignore"=>[".metis/**", "**.md"]}}, jobs=verify,integration
fuzz.yml: ok, on={"schedule"=>[{"cron"=>"0 4 * * 1"}], "workflow_dispatch"=>nil}, jobs=fuzz
release.yml: ok, on={"push"=>{"tags"=>["v*"]}, "workflow_dispatch"=>nil}, jobs=version,ui,build,musl,macos,sbom-and-sums,publish
```

All three parse. This is the YAML parse of Definition of Done item 5;
`actionlint` was not run. The coder's careful read stands beside it.
