# phase-1-gate — Phase 1 gate: composed-system validation

- **Type:** gate | **Risk:** high | **Priority:** p2
- **Coder:** claude-code/opus-5-5 | **Date:** 2026-11-28

## Phase being validated

Phase 1: Push. Release v0.0.3 (commit 860a5bd9bf80) on both gate hosts
and the laptop client. Gate host A (no GPU) is target `core`; gate host B
(GPU) is target `compute`. Names, addresses and users are in
`.local/hosts.md` only (ADR-0012 rule 4).

## Composition scenarios

From `.metis/plans/phase-1-plan.md`, Phase Gate:

1. Ship installed from a release with `install.sh` on two machines, as two independent targets
2. A real Dockerfile project and a real multi-service Compose project pushed from the laptop over ssh, serving on their published ports
3. A database with its data on a host path runs under Ship; data intact after redeploy, stop, start, remove and a host reboot
4. After a host reboot a tailnet-published service serves again without a person; a bind failure shows in `ship status`; unit ordering found and written into `docs/service.md`
5. A GPU workload runs under Ship on the GPU machine, after confirmation of its reservation
6. The workloads run under Ship in place of the previous orchestrator for at least two days
7. A failed build and a failed health check each leave the previous release serving
8. A `ship` group user with no terminal runs `ship push --wait -o json`: result line and exit code per contract; a confirmation file exits 3, and deploys after `compose.confirm accept` for that project
9. Stopping Docker shows `unknown` everywhere and changes nothing; killing the daemon mid-deploy leaves an `interrupted` operation
10. Containers, networks and volumes Ship did not create are unchanged on both machines
11. Every `-o json` output matches its recorded fixture; no test secret appears in any output

Performance:

- P1. A push with no source change reaches `succeeded` in under 30 s on a LAN, build cache warm
- P2. Idle daemon resident memory with ten projects, measured and recorded in the README
- P3. Uploading a 500 MB tree stays under a fixed client and daemon memory bound

## Workloads (the Human's decision, 2026-11-28)

- Dockerfile project: the maintainer's `noted` app, on gate host A.
- Multi-service Compose project: the maintainer's `tradeoff-studio` (app and MySQL), on gate host A.
- Database on a host path: a fresh Postgres 17 under Ship on gate host A, data under a gate-only directory beneath `/srv`, seeded with test rows.
- GPU workload: Ollama 0.33.3 with an NVIDIA reservation on gate host B, its models on the existing host path.

Gate-only Compose files live in a scratch directory outside every
repository. The workload repositories are not changed; anything a project
needs to deploy is recorded as a finding or supplied through Ship config
and secrets.

## Declared file scope

- **owned_paths:** .metis/briefs/phase-1-gate.md, README.md, docs/service.md
- **read_only_paths:** everything else

README.md only for the idle-memory figure (P2); docs/service.md only for
unit ordering (scenario 4), if it is found. No product code changes: a
defect is a finding with file:line, expected and actual.

## Rules for this run

- No sudo, no reboot, no restart of Docker or the ship service. A step
  that needs root is PENDING (Human) with its exact command.
- Nothing under `/srv` is written except through the two gate containers.
- No object Ship did not create is changed. Inventory before and after.
- Test secrets are generated for the run and checked absent from every
  output; none is written here.

## Evidence criteria

- [ ] All phase slices coded and reviewed
- [ ] Cross-module integration tests pass
- [ ] No interface mismatches at seam points
- [ ] Performance/resource usage acceptable

## Report

(Filled during execution with actual evidence)
