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

- [x] All phase slices coded and reviewed (ws-1.1..1.14, fix-0007..0010 archived; open: advisories f-055, f-056)
- [ ] Cross-module integration tests pass — run 1: scenario 2 fails for the decided Compose workload (G-1, G-2); 4, 6, 9 and the reboot parts of 3 and 10 are PENDING (Human); run 2 (v0.0.5-rc.1): R1–R9 PASS, `tradeoff-studio` deployed unedited; new finding G-4 (P2 proposed)
- [x] No interface mismatches at seam points — every `-o json` output produced matches its fixture; `status-interrupted.json` not produced yet; run 2: all outputs match, the exec fixtures included; `status-interrupted.json` and `status-recovery-failed.json` not produced in run 2
- [ ] Performance/resource usage acceptable — P1, P2 measured and within; P3 measured, no bound in the plan

## Report

### Run 1 — 2026-11-28, v0.0.3 — Coder's evidence; verdict is the Human's

Hosts: gate host A (no GPU, target `core`) and gate host B (GPU, target
`compute`), Ubuntu 26.04 x86_64, Docker Engine 29.10.1, Compose 5.8.0,
both daemons v0.0.3 under systemd (host A started 21:14:24 GMT, host B
21:16:16 GMT, `NRestarts=0`). Laptop client: release 0.0.3, darwin arm64.
Branch `feature/phase-1-push`; `metis verify --pre`: ALL GREEN.
Everything below was run by the agent from the laptop over the ssh
targets, or over ssh as the login user (groups `docker`, `ship`), without
sudo, 21:18–21:50Z, unless marked "the Human". Every client command ran
with stdin from `/dev/null` and no terminal. Gate-only Compose files and
the stand-in copy below were in a scratch directory outside every
repository; no workload repository was changed. Test secrets were 32-hex
values generated for this run with `openssl rand -hex 16`.

#### Scenario 1: install from a release on two machines — PASS (the Human)

- **The Human, 2026-11-28, both hosts:** `install.sh --version v0.0.3`,
  `sudo install` to `/usr/local/bin`, `sudo systemctl restart ship`.
- **Observed:** `ship --version` over ssh on both hosts:
  `ship 0.0.3 (commit 860a5bd9bf80, linux-x86_64)`; laptop
  `ship 0.0.3 (commit 860a5bd9bf80, macos-aarch64)`. `ship host -o json`
  from the laptop, each target in its own client config: `version`
  `0.0.3`, `api_version` `v1`, `docker.status` `ready`; capacity 8 CPUs /
  61.2 GiB (A) and 16 CPUs / 14.5 GiB (B). `ship projects -o json` on
  both was `{"projects": []}` at the start, identical to
  `projects-empty.json`. Two targets, each its own daemon; nothing moves
  between them.

#### Scenario 2: Dockerfile and multi-service Compose project over ssh — FAIL (Compose project as decided); Dockerfile PASS

- **Dockerfile, `noted`, host A.** `ship push <noted> --file Dockerfile
  --port 3000 --wait -o json` (the repository also has a `compose.yaml`
  for its local database, so `--file` is needed). 21:22:52–21:23:27Z,
  exit 0, result `succeeded`, service `web` `running_unverified`,
  endpoint host A's tailnet address `:3000` (`publish.address` `auto`).
  `GET /` 200 from the laptop. The app needs a database:
  - created role and database `noted` in the gate Postgres (scenario 3);
  - `ship secrets set --project noted DATABASE_URL --stdin`
    (`postgresql://noted:<test secret>@<host A tailnet address>:55432/noted`);
    `ship redeploy noted` exit 0;
  - the schema migration is a one-off command and Ship has no job
    command: run once with `docker exec <container> node scripts/migrate.mjs`
    → `Notebooks and notes database is ready.`
  - `GET /api/health` → `{"status":"ok","release":"local"}` (21:23:48Z).
- **Compose, `tradeoff-studio`, host A — cannot be deployed unmodified.**
  - Push 1 (21:24:00Z): exit 1, `invalid_request` in `validating`:
    `docker compose config could not read docker-compose.yml (exit 1)`.
    Reproduced on the laptop with the file alone:
    `required variable DB_PASSWORD is missing a value: run make env`.
    The file takes both MySQL passwords by interpolation,
    `${DB_PASSWORD:?run make env}`, from a `.env` that `make env` writes.
  - `ship secrets set --project tradeoff-studio DB_PASSWORD|DB_ROOT_PASSWORD --stdin`,
    push 2 (21:24:56Z): the same failure. Secrets reach containers only
    through per-service env files; `compose config` and `up` run with no
    variable from Ship (finding G-2). `.env` is excluded by default.
  - `ship push --dry-run` also lists `.npmrc (credential_store)` and
    `.git (git_metadata)` as excluded; the project needs both (G-1).
- **Stand-in, to find every blocker** (project `ts-standin`, a scratch copy
  with three edits, each the minimum for the next step):
  1. interpolated `environment` entries removed, the values given as
     project secrets `DATABASE_URL`, `MYSQL_PASSWORD`, `MYSQL_ROOT_PASSWORD`:
     validating passes; without a terminal exit 3 with 2 confirm items
     (`services.db.cap_add`, `services.studio.ports[0]` 0.0.0.0:7450);
     with `--confirm`, `build_failed`:
     `failed to get build context git: stat /var/lib/ship/snapshots/…/.git: no such file or directory`;
  2. `additional_contexts: git: .git` removed: `build_failed`,
     `COPY package.json pnpm-lock.yaml .npmrc .node-version ./` →
     `"/.npmrc": not found` (its content is `save-exact=true`,
     `engine-strict=true`, no credential);
  3. `.npmrc` written by a `RUN printf` in the Dockerfile instead of
     copied: 21:25:40–21:26:32Z exit 0, `db` and `studio` `healthy`,
     endpoint `0.0.0.0:7450`; `GET /healthz` →
     `{"status":"ok","version":"dev","db":"ok"}`.
- **What the real project needs** (not done, the project is not edited):
  a way to name `.npmrc` and `.git` for the snapshot (G-1), and a way to
  give Compose its interpolation variables from Ship secrets, or the
  file rewritten to take `DATABASE_URL`/`MYSQL_*` from env files (G-2).
- **Verdict:** the Dockerfile half passes. The Compose half fails with
  the workload the Human chose; Ship deploys a multi-service Compose
  project with a database (the stand-in) once those three edits are made.

#### Scenario 3: database on a host path — PASS for redeploy, stop, start, remove; reboot PENDING (Human)

- **Setup:** Postgres 17 (`docker.io/library/postgres:17`), bind
  `/srv/ship-gate/postgres:/var/lib/postgresql/data`, published
  `55432:5432` (chosen here so the previous setup's port 5432 stays
  free), healthcheck `pg_isready`, `restart: unless-stopped`, project
  `gate-postgres`, password from `ship secrets set POSTGRES_PASSWORD --stdin`.
  Push 21:20:26–21:20:42Z (scenario 8). Seeded 21:20:5xZ:
  `CREATE TABLE gate_rows(id int primary key, note text, created timestamptz default now())`,
  1000 rows `md5(g)`; check query
  `SELECT count(*), md5(string_agg(id||note, ',' ORDER BY id))` →
  `1000|be085558892206685ba98ee641233a55`, read from the laptop over TCP
  with the secret password.
- **Action and actual** (check query after each, from the laptop):

  ```
  21:21:41Z ship redeploy gate-postgres  exit 0 succeeded  healthy        1000|be085558…233a55
  21:22:05Z ship stop gate-postgres      exit 0 succeeded  env stopped    connection refused (container Exited (0))
  21:22:06Z ship start gate-postgres     exit 0 succeeded  healthy        1000|be085558…233a55
  21:22:26Z ship remove gate-postgres    exit 3 (no terminal, no --confirm; nothing sent)
  21:22:26Z ship remove --confirm        exit 0 succeeded  env removed; no Ship container or network left
  21:22:27Z ship push (no --recreate)    exit 3 confirmation_required "the environment was removed; … Push with --recreate"
  21:22:27Z ship push --recreate         exit 0 succeeded  healthy (21:22:39Z) 1000|be085558…233a55
  ```

  (Exit 3 for a push after removal was confirmed on `gate-neg`, where the
  exit code was captured.)
- **Reboot:** not run (no reboot by the agent). PENDING (Human), below.

#### Scenario 4: tailnet-published service back after a reboot; unit ordering — PENDING (Human)

- Needs a reboot. The tailnet-published service is `noted` (Dockerfile
  projects publish on `publish.address`; Compose files keep their own
  `ports`, here `0.0.0.0`, ADR-0008).
- **Read-only, both hosts:** `docker.service` has
  `After=docker.socket containerd.service network-online.target`, no
  drop-in, and no ordering against `tailscaled.service`;
  `ship.service` has `After=network-online.target docker.service`;
  `net.ipv4.ip_nonlocal_bind = 0`. So nothing orders Docker after the
  tailnet address exists, and a published port on that address may fail
  to bind at boot. This is not observed; only the reboot shows it.
  `docs/service.md` is not changed: the ordering has to be found by the
  reboot first.

#### Scenario 5: GPU workload — PASS

- Ollama 0.33.3, `ports 11434:11434`, `/srv/ollama:/root/.ollama`,
  `deploy.resources.reservations.devices [{driver: nvidia, count: all, capabilities: [gpu]}]`
  (the homelab A.7 shape), project `ollama`, host B.
- Push without confirmation (21:26:4xZ): exit 3, three confirm items:
  the host path, `0.0.0.0:11434`, and
  `reserves host devices through a container runtime (capabilities gpu, driver nvidia, count -1)`.
  Push with `--confirm`: 21:26:47–21:27:38Z exit 0, `running_unverified`,
  endpoint `0.0.0.0:11434`.
- GPU inside the container: `docker exec … nvidia-smi -L` →
  `GPU 0: NVIDIA GeForce RTX 3050 Ti Laptop GPU`; `HostConfig.DeviceRequests`
  `[{"Driver":"nvidia","Count":-1,"Capabilities":[["gpu"]]}]`; Ollama log
  `inference compute … library=CUDA compute=8.6 … total="3.7 GiB"`.
  `/api/tags` lists the two models already on the host path;
  a 5-token `qwen3:4b` generation succeeded and `/api/ps` showed
  `size_vram` 2.73 GB of 3.21 GB; host `nvidia-smi` showed
  `llama-server 2700 MiB`.

#### Scenario 6: two days in place of the previous orchestrator — PENDING (soak started)

Workloads left running, with the time each began serving its current
container (`State.StartedAt`, and the push or health result):

| Workload | Target | Address | Serving since (UTC) |
|---|---|---|---|
| `noted` (Dockerfile) | core | host A tailnet address `:3000` | 21:30:21Z (P1 push recreated it) |
| `gate-postgres` | core | `0.0.0.0:55432` | 21:22:28Z, healthy 21:22:39Z |
| `ollama` (GPU) | compute | `0.0.0.0:11434` | 21:27:32Z, pushed 21:27:38Z |
| `ts-standin` (Compose stand-in, not the decided workload) | core | `0.0.0.0:7450` | 21:30:44Z, healthy 21:30:49Z |

`tradeoff-studio` as decided is not running (scenario 2).

#### Scenario 7: failed build and failed health check keep the previous release — PASS

Throwaway Dockerfile project `gate-neg` (busybox httpd), port 18080, host A.
- v1 21:28:38Z exit 0, `GET /` → `v1`. v2 with `RUN … && false`:
  exit 1, `build_failed` in `building`, `release_id` null; `GET /` → `v1`;
  `ship status`: `last_deployment` the v1 release, `succeeded`;
  `ship deployments`: the failed deployment (release null) above the v1 one.
- v2 with a passing `HEALTHCHECK`: exit 0, `healthy`, `GET /` → `v2-healthy`.
  v3 with `HEALTHCHECK … CMD exit 1`: 21:29:07–21:29:32Z exit 1,
  `health_check_failed` in `verifying`. Events: `verifying web` 21:29:18Z,
  `bringing release rel_…85gr up again` 21:29:21Z, container recreated
  21:29:22–21:29:32Z, `release rel_…85gr is running again`. Afterwards
  `GET /` → `v2-healthy` three times, `ship status` last deployment the
  v2 release, service `healthy`.
- The previous release serves again after the failure, not throughout
  it: the new release runs while it is verified, then the previous
  containers are recreated (10 s here, the stop timeout of an httpd that
  ignores SIGTERM). This is the behaviour accepted in ws-1.7 (Human,
  2026-11-27: "recreated, with a short gap, and volumes are kept").

#### Scenario 8: no terminal, `ship push --wait -o json`, exit 3, `compose.confirm accept` — PASS

- Client on the laptop, stdin `/dev/null`, no tty, over the ssh target as
  the login user (member of `ship`).
- `gate-postgres` push 1, 21:20:14Z: exit 3; 13 event lines then one
  result line, `status` `failed`, `failure.code` `confirmation_required`,
  `phase` `validating`, two items (host path read-write, `0.0.0.0:55432`),
  `deployment_id` null, `services` [] — nothing deployed.
- `ship settings set compose.confirm accept --project gate-postgres`:
  without `--confirm` exit 3 `not changed: confirm on a terminal, or pass --confirm`;
  with `--confirm` exit 0; `settings get --project` → `accept`, the host
  value stays `ask`.
- Push 2, 21:20:26Z: exit 0, event `accepted by policy: compose.confirm
  is accept for the project, set by operator at 2026-11-28T21:20:21.674Z`,
  result `succeeded`, `healthy`, endpoint `0.0.0.0:55432`.
- Exit codes seen across the run: 0, 1 (`build_failed`,
  `health_check_failed`, `invalid_request`), 2 (`--port 99999`), 3
  (confirmation; push after removal; `remove` without `--confirm`).
  Every `--wait -o json` stream (12 captured) ends with exactly one
  `"type":"result"` line.

#### Scenario 9: Docker stopped shows `unknown`; daemon killed mid-deploy — PENDING (Human)

Both need root. The daemon runs as `ship`: `kill -0 <pid>` →
`Operation not permitted`; `systemctl kill --no-ask-password -s KILL ship`
and `systemctl stop --no-ask-password docker` → `Access denied … requires
interactive authentication`. Neither changed anything. Commands for the
Human are below.

#### Scenario 10: objects Ship did not create unchanged — PASS (both hosts, before the reboots)

- **Before** (21:18Z, before any Ship action): full `docker inspect` of
  every container, network and volume on both hosts, kept in the
  scratch directory. Host A: no container, no volume, networks `bridge`,
  `host`, `none`. Host B: container and volume `ship-gate-sentinel`, the
  same three networks.
- **After** (21:50Z, after every scenario and the cleanup): host B's
  sentinel container `docker inspect` identical field for field (no
  restart happened in between); volume inspect identical; `/data/seed`
  sha256 `484211ae…838c24`, equal to `~/ship-gate/volume-before.sha256`.
  `bridge`, `host`, `none` identical on both hosts. Every other
  container, network and volume now present carries a
  `ship_env_…` Compose project name and Ship's labels.
- The seed hash was read with `docker run --rm -v ship-gate-sentinel:/data:ro busybox:1.37`
  (twice, before and after), as in Phase 0; that container is removed
  on exit.
- Not covered: after the reboots (PENDING step 4).

#### Scenario 11: JSON matches fixtures; no test secret in any output — PASS (except `status-interrupted.json`, not produced)

- Each output was compared with its fixture by key paths and value types
  (arrays merged, `null` allowed where the fixture has a value); the
  comparator reports a difference for a wrong pairing (`status.json`
  against `projects` output and against a never-deployed status).
  All match:
  `host.json` (A, B); `projects.json` (A with 12 projects, B);
  `projects-empty.json` (identical); `status.json` (gate-postgres,
  ts-standin, noted, ollama, removed gate-neg);
  `status-never-deployed.json` (tradeoff-studio); `deployments.json`
  (gate-postgres, gate-neg with failures and a removal); `logs.jsonl`
  (gate-postgres, ts-standin/studio); `push-wait-succeeded.jsonl` (2);
  `push-wait-failed.jsonl` (confirmation, build and health failures).
  Timestamps are all ISO 8601 UTC with milliseconds.
- `status-interrupted.json` needs scenario 9's daemon kill: PENDING.
- **Secrets:** the four test values were searched (`grep -rlF`) in every
  captured output: all `--wait -o json` streams, `status`, `deployments`,
  `logs` (text and JSON) for every project, `secrets list`, `vars list`,
  the daemon journal on both hosts since start, `docker history
  --no-trunc` and `docker image inspect` of every image Ship built on
  host A, and through `ship open`: `GET /`, and for four projects
  `status`, `deployments`, `secrets`, `vars`, `logs`, and every
  operation and its events (61 responses). Found in none. Positive
  control: the value is found in `docker inspect` of the container that
  received it, as `ship secrets set --help` documents. The generated
  Compose files under `/var/lib/ship` (mode 0700) are not readable
  without root and were not checked.

#### Performance

| Check | Measured | Threshold | Status |
|---|---|---|---|
| P1 no-change push, warm cache | `noted` 7.33 s and 7.01 s wall (uploading → succeeded about 6.5 s, of which verifying about 5 s); Compose stand-in 17.0 s | < 30 s | PASS |
| P2 idle RSS, ten projects | host A, 10 environments running (11 containers; 12 project rows, 2 removed or never deployed), 10.8 min after the last request, daemon up 32.7 min: VmRSS 14 312 kB (VmHWM 17 548 kB, the 500 MB upload), 12 threads, 2 CPU ticks (0.02 s) over 60 s | recorded in README | PASS |
| P3 500 MB tree | 50 × 10 MB random files (500 000 049 bytes, incompressible): exit 0, upload 9.5 s, wall 16.9 s. Client max RSS 18.6 MiB (`/usr/bin/time -l` 19 480 576 bytes). Daemon VmRSS sampled every 0.5 s: 14.5–17.2 MB during the upload; VmHWM 17 416 kB before, 17 548 kB after | the plan names no number | measured; whether 18.6 MiB / 17.2 MB is the bound is the Human's to set |

### Findings

| Id | Finding | Proposed severity | Offending slice | Filed as |
|---|---|---|---|---|
| G-1 | No way to name a default-excluded path. ADR-0005 rule 2 and ws-1.4 ("include one only when the operator names it"): `crates/ship/src/push.rs:138` calls `scan(&root, &Options::default())`; `Options.include` (`crates/ship-source/src/scan.rs:54`) is never set and `ship push` has no flag for it. Expected: the operator can send `.npmrc` and `.git`. Actual: `.npmrc` (no credential in it) and the `.git` build context cannot be sent; `tradeoff-studio` does not build | P1 for this gate (blocks scenario 2 with the decided workload) | phase-1-ws-1.4 / ws-1.9 (archived) | the Human |
| G-2 | Compose interpolation gets nothing from Ship. `compose config` (`crates/ship-daemon/src/compose_import.rs:138`) and `up` run with no variables from config values or secrets; those go only to per-service env files (`crates/ship-daemon/src/config.rs:514`). `.env` is excluded and cannot be named (G-1). Expected (ADR-0009 rule 5, "passed to Compose"; scenario 2): a Compose project's credentials supplied as Ship secrets. Actual: a file that interpolates `${DB_PASSWORD:?…}` fails `invalid_request` in validating. Whether secrets should feed interpolation is a design question for the Human (ADR-0008 rule 7 treats interpolated output as sensitive) | P1 for this gate | phase-1-ws-1.8 / ws-1.10 (archived) | the Human |
| A-1 | A push with no source change records a new release and recreates every container, a database too: the stand-in's MySQL restarted at 21:30:38Z on a no-change push. It follows from the accepted per-release image tag and Compose file (ws-1.7) | advisory | phase-1-ws-1.7 / ws-1.8 | — |
| A-2 | `count: all` in a GPU reservation is shown as `count -1` in the confirm item | advisory, cosmetic | phase-1-ws-1.8 | — |
| A-3 | A one-off command (a migration) has no Ship command in Phase 1; `noted` needed `docker exec` once | advisory | — | — |
| A-4 | Only `push` takes `--to`; reading another target needs `ship target use` or a second config | advisory | — | — |

### PENDING (Human)

In this order. `A`/`B` are the two hosts; targets `core`/`compute` on the
laptop. Each command that needs root is marked `[host, root]`.

1. **Scenario 9a, Docker stopped (host B, any time).** On the laptop, an
   observer, current target `compute`:

   ```sh
   while :; do date -u +%T; ship host -o json | jq -r .docker.status
     ship status ollama -o json | jq -c '[.services[].status]'
     ship projects -o json | jq -c '[.projects[].environments[].status]'; sleep 5; done
   ```

   `[B, root]` `sudo systemctl stop docker.socket docker.service; sleep 60; sudo systemctl start docker`.
   Expected: service and environment status `unknown`, `ship host`
   `unreachable`, the UI the same; `systemctl show ship -p MainPID,NRestarts`
   unchanged; after the start Ollama runs again (Docker's
   `unless-stopped`) and nothing new is in `ship deployments ollama`.
2. **Scenario 9b, daemon killed mid-deploy (host A, throwaway project).**
   On the laptop, a directory with this Dockerfile, so that `verifying`
   lasts about 90 s:

   ```
   FROM busybox:1.37
   HEALTHCHECK --interval=5s --start-period=120s CMD test -e /tmp/ok
   CMD ["sh","-c","sleep 90; touch /tmp/ok; sleep infinity"]
   ```

   `ship push . --project gate-kill --to core --wait -o json; echo $?`;
   once the stream shows `"phase":"verifying"`:
   `[A, root]` `sudo systemctl kill -s KILL ship`.
   Expected: systemd restarts the daemon; the push exits 93 (or 94 and
   then 93 after reconnecting); `ship status gate-kill -o json` has
   `interruption` naming `verifying` and `ship push --project gate-kill`
   (nothing succeeded before), and matches `status-interrupted.json`;
   `ship deployments gate-kill` shows `interrupted`. A second run killed
   during `building` (add `RUN sleep 60` before `CMD`) leaves
   `interruption` null. Then `ship remove gate-kill --confirm`.
3. **Reboot host A (scenarios 3 and 4)** `[A, root]` `sudo reboot`. After
   it, from the laptop, without touching the host:
   - `ship status noted -o json`, `ship status gate-postgres -o json`,
     `ship status ts-standin -o json`;
   - `curl http://<A tailnet address>:3000/api/health` → `"status":"ok"`;
   - the check query on port 55432 →
     `1000|be085558892206685ba98ee641233a55`;
   - over ssh: `uptime -s`;
     `journalctl -b -u tailscaled -u docker -u ship -o short-iso | grep -E 'Started|Starting'`;
     `docker inspect --format '{{.Name}} {{.State.Status}} {{.State.Error}}' $(docker ps -aq --filter label=dev.ship.project)`.
   If `noted` is not running and its `State.Error` is a bind error on
   the tailnet address, that is the unit-ordering case: `ship status
   noted` must say so, and the ordering that fixes it is to be found
   then (for example a drop-in making `docker.service`
   `After=`/`Wants=tailscaled.service`, which is untested here) and
   written into `docs/service.md`.
4. **Reboot host B (scenario 3's reboot on the GPU host, scenario 10)**
   `[B, root]` `sudo reboot`; then `ship status ollama -o json`,
   `curl http://<B>:11434/api/version`, `docker exec <ollama> nvidia-smi -L`,
   and the scenario 10 comparison against `~/ship-gate/*-before.json`
   on host B (`docker inspect ship-gate-sentinel`, the volume's
   `/data/seed` sha256 `484211ae…838c24`).
5. **Soak (scenario 6), no earlier than 2026-11-30 21:31Z** (two days
   after the last workload began serving): for `noted`, `gate-postgres`,
   `ollama` (and `ts-standin`) `ship status P -o json` (`restarts`,
   `status`), `ship deployments P -o json` (no deployment after this
   run's), the health URLs above and the check query. Restart counts and
   anything that needed a person are the soak's result.

### Run 1 status

| # | Scenario / check | Verdict |
|---|---|---|
| 1 | Install from a release on two machines | PASS (the Human's install, evidence here) |
| 2 | Dockerfile and Compose projects over ssh | FAIL (Compose as decided: G-1, G-2); Dockerfile PASS; Compose stand-in PASS |
| 3 | Database on a host path | PASS for redeploy, stop, start, remove; reboot PENDING (Human) |
| 4 | Tailnet-published service after reboot; unit ordering | PENDING (Human) |
| 5 | GPU workload after confirmation | PASS |
| 6 | Two-day soak | PENDING (started) |
| 7 | Failed build and failed health check | PASS |
| 8 | No terminal, `--wait -o json`, exit 3, `compose.confirm accept` | PASS |
| 9 | Docker stopped `unknown`; daemon killed mid-deploy | PENDING (Human) |
| 10 | Objects Ship did not create unchanged | PASS before the reboots |
| 11 | JSON matches fixtures; no test secret in output | PASS; `status-interrupted.json` PENDING with 9 |
| P1 | No-change push < 30 s | PASS (7.0–7.3 s; Compose 17.0 s) |
| P2 | Idle RSS with ten projects in README | PASS (14.0 MB, README updated) |
| P3 | 500 MB upload memory bound | measured (client 18.6 MiB, daemon 17.2 MB); bound not set by the plan |

Not flipped coded. The gate verdict is the Human's; the reboots, the
soak and scenario 9 are outstanding, and G-1 and G-2 need a decision.

### Decisions after run 1 (the Human, 2026-11-28)

- G-1 and G-2 are fixed now, before the gate is run again, each as a fix
  slice ahead of this gate. Run 2 deploys the decided `tradeoff-studio`
  unedited, and its soak starts then.
- A-1 to A-4 are taken into Phase 1 as slices ahead of this gate too.
- P3: no memory bound is set yet. The measured figures stand as a record.
- Scenario 9 is to be scripted: the Human starts a root watcher on each
  host once, and the run drives the timing from the laptop.

### Run 1, continued — 2026-11-28, v0.0.3: scenario 9 and the reboots

Run from the laptop after the Human started a root watcher on each host
(a script that waits for a trigger file, then kills the daemon or stops
Docker for 60 s; it does nothing else) and, later, rebooted both hosts.
Evidence is kept outside the repository.

#### Scenario 9a: Docker stopped (host B) — PASS

- **Action:** `systemctl stop docker.socket docker.service`, 60 s, `systemctl start docker`, with `ship host`, `ship status ollama` and `ship projects` read every 4 to 5 s.
- **Actual:** 22:17:00Z to 22:18:04Z every reading was `host=unreachable`, service `unknown`, environment `unknown`; `ready` and `running_unverified` before and after. Ship daemon `MainPID=8971 NRestarts=0` before and after. `ship deployments ollama -o json` byte-identical before and after. Ollama answered again, GPU visible in the container (Docker's restart policy).

#### Scenario 9b: daemon killed mid-deploy (host A, throwaway project) — PASS

- **Killed in `verifying`** (`systemctl kill -s KILL ship`, 0.9 s after the phase started): `ship push --wait -o json` exit 93, result `status: interrupted`, `failure.phase: verifying`; systemd restarted the daemon (`NRestarts` 0 to 1); `ship status -o json` has `interruption` naming the deployment, its operation and release, `phase: verifying`, `command: ship push --project gate-kill`; its keys match `status-interrupted.json`.
- **Killed in `building`** (second push of the same project, during `RUN sleep 60`): exit 93, `failure.phase: building`; `NRestarts` 1 to 2; `ship deployments` lists both as `interrupted`; `interruption` unchanged (still the first, nothing having succeeded since). A build kill on a project with no earlier interruption was not run.
- The other projects on host A were not restarted by either kill; the database check query returned the same 1000 rows and checksum. The throwaway project was removed.

#### Reboots (scenarios 3, 4 and 10) — PASS except the Compose stand-in (G-3)

Both hosts rebooted by the Human at about 22:29Z.

- Host A: `ship`, `docker` and `tailscaled` active; every Ship container `running`, `State.Error` empty. The Dockerfile project answers its health URL on the tailnet address (port bound to the tailnet address, no bind error). The database on the host path: `1000|be085558892206685ba98ee641233a55`, as before. `interruption` null on all three projects.
- Unit ordering (scenario 4): on this boot `docker.service` started after the tailnet was up on host A, with no ordering between the units on either host, so the bind failure was not seen and nothing was learned for `docs/service.md`. One boot does not rule the case out.
- Host B: Ollama `running_unverified`, answers on its port, GPU visible in the container. The sentinel volume's `/data/seed` sha256 and `docker volume inspect` are identical to the inventory; the sentinel container differs only in `HostConfig.Dns` (`null` in the 2026-11-27 inventory, `[]` now), which is Docker's own rendering.
- **G-3 (FAIL): the Compose stand-in did not come back serving.** Docker started both containers at the same instant after the boot, the Compose file's `depends_on: condition: service_healthy` notwithstanding. The app's start-up hook got `ECONNREFUSED` from the database, the process stayed up and answered 500; `ship status` showed `db healthy`, `studio unhealthy`, correctly. `ship restart PROJECT` restarted both services together and reproduced it. `ship restart PROJECT/studio` put it right (healthy, 200).

### Decisions after the reboots (the Human, 2026-11-28)

- **No soak.** Scenario 6 ("for at least two days") is dropped for this gate.
- G-3 is fixed in Phase 1 by two slices ahead of this gate: `ship restart PROJECT` in dependency order, and recovery after a reboot.

Still open for this gate: the fix slices, then run 2 with the decided `tradeoff-studio` unedited, including a reboot of host A.

Left on the hosts: on A, projects `noted`, `gate-postgres`, `ts-standin`
running; `tradeoff-studio` (never deployed, two secrets set);
`gate-neg`, `gate-big`, `gate-p1`..`gate-p6` removed (records, release
files, the 500 MB snapshot and their built images stay, as `remove`
keeps them); role and database `noted` in the gate Postgres; data in
`/srv/ship-gate/postgres`; `compose.confirm accept` for `gate-postgres`
only. On B, project `ollama` running. Daemons, units and Docker
untouched.

### Decisions before run 2 (the Human, 2026-11-30)

- Run 2 is on release candidate v0.0.5-rc.1 (commit 3ff867e5c61e). The
  Human installed it on both gate hosts and restarted the daemons; the
  laptop client was installed with `install.sh --version v0.0.5-rc.1`.
  All three report that version.
- **No reboot in run 2.** Decided by the Human on 2026-11-30. Recovery
  after a host reboot (feat-0004) is therefore not observed on a gate
  host in this run. Its evidence is the real-Docker test
  `tests/real_reboot.rs`, which restarts the Engine in CI. G-3's other
  half, `ship restart PROJECT` in dependency order (fix-0015), is run on
  host A.
- Unchanged from 2026-11-28: no soak (scenario 6 dropped), no P3 memory
  bound, `ship open --to` on a local target accepted as it is (f-069
  waived, revisit in Phase 2).

## Run 2 plan

Same hosts, targets and rules as run 1 ("Rules for this run" above): no
sudo, no reboot, no restart of Docker or the ship service, nothing
changed that Ship did not create, the workload repositories not edited,
test secrets generated for the run and written nowhere here. Every
client command runs from the laptop with stdin from `/dev/null` and no
terminal, unless a step says otherwise.

What run 2 must show, in this order:

| # | Check | Fix under test | Passes when |
|---|---|---|---|
| R1 | Versions and inventory | — | laptop and both daemons report 0.0.5-rc.1; a full `docker inspect` inventory of both hosts is taken before anything else; the workloads left by run 1 (`noted`, `gate-postgres`, `ts-standin`, `ollama`) are as `ship status` says after the upgrade, and the database check query still returns `1000|be085558892206685ba98ee641233a55` |
| R2 | The decided `tradeoff-studio`, unedited, pushed to host A and serving | fix-0011, fix-0012 | the repository is not changed; `.npmrc` and `.git` are named for the snapshot with what fix-0011 added; both MySQL passwords reach Compose interpolation from Ship secrets with what fix-0012 added; the push ends `succeeded`, `db` and `studio` are `healthy`, and `GET /healthz` answers `"status":"ok"` with `"db":"ok"`. If its port is the stand-in's, `ts-standin` is stopped first and that is recorded |
| R3 | `ship restart tradeoff-studio` | fix-0015 | services restart in dependency order (the events or container start times show `db` healthy before `studio` starts), and `/healthz` is `ok` afterwards. This is the command that reproduced G-3 in run 1 |
| R4 | A push with no change | fix-0013 | for `tradeoff-studio` and `gate-postgres`: container ids and `State.StartedAt` identical before and after, the push `succeeded`, the check query unchanged. P1 is measured again on the same pushes (under 30 s) |
| R5 | GPU confirm text | fix-0014 | a push of the Ollama file without `--confirm` exits 3, deploys nothing, and the device item reads `count all`, not `count -1`. The running `ollama` is not redeployed |
| R6 | A one-off command | feat-0002 | the `noted` schema migration runs through Ship's own command, with its output and exit code, in place of run 1's `docker exec`; a failing command reports its exit code |
| R7 | `--to` on every client command | feat-0003 | each read command (`host`, `projects`, `status`, `deployments`, `logs`, and the others the help lists) answers for `core` and for `compute` with `--to`, the current target unchanged throughout |
| R8 | Scenario 10 again | — | the inventory after the run: every object Ship did not create identical to R1's, on both hosts |
| R9 | Scenario 11 again | — | every `-o json` output produced in this run matches its fixture, new fixtures of the fix slices included; no test secret of this run in any captured output or in the daemon journals |

Not repeated, having passed in run 1 with no fix touching them:
scenarios 1 (the install itself), 3, 5, 7, 8, 9, and P2, P3. Not run, on
the Human's decisions: scenario 6 and any reboot (scenario 4 and the
reboot parts of 3 and 10 stand on run 1's evidence).

After R2 passes, `ts-standin` is removed with `ship remove --confirm`
(it was only ever a stand-in) and that is recorded.

A defect is a finding with file:line, expected and actual; no product
code is changed. A step that needs root or a person is PENDING (Human)
with its exact command. The report goes below as "Run 2", scenario by
scenario with times, commands, exit codes and what was observed, then a
status table. The slice is not flipped: the verdict is the Human's.

### Run 2 — 2026-11-30, v0.0.5-rc.1

Coder's evidence; the verdict is the Human's. Release candidate
v0.0.5-rc.1 (commit 3ff867e5c61e) on both gate hosts and the laptop
client; branch `feature/phase-1-push`. Run by the agent from the laptop,
17:49–17:57Z, with stdin from `/dev/null` and no terminal; every client
command named its target with `--to core` or `--to compute` (current
target `compute` throughout). Over ssh only reads (`docker inspect`,
`docker events`, `journalctl`, GET on the daemon socket) and one
`docker run --rm` of `busybox:1.37` reading the sentinel volume read-only,
as in run 1. No sudo, no reboot, no restart of Docker or the ship service.
Test secrets: two 32-hex values generated with `openssl rand -hex 16`
for this run. Evidence is kept outside the repository.

#### R1: versions and inventory — PASS

- 17:49:00Z `ship --version`: laptop `ship 0.0.5-rc.1 (commit 3ff867e5c61e, macos-aarch64)`;
  over ssh on both hosts `ship 0.0.5-rc.1 (commit 3ff867e5c61e, linux-x86_64)`.
  `ship host --to core|compute -o json`: `version` `0.0.5-rc.1`,
  `api_version` `v1`, `docker.status` `ready`. Daemons: host A started
  17:21:01 GMT, host B 17:21:11 GMT, `NRestarts=0`.
- 17:49:07–17:49:08Z full inventory of both hosts before anything else:
  `docker inspect` of every container, `docker network inspect` of every
  network, `docker volume inspect` of every volume, image list, TCP
  listeners. Host A: 4 containers, 3 Ship networks, 1 Ship volume, all
  with Ship's labels; `bridge`, `host`, `none`. Host B: Ollama (Ship),
  `ship-gate-sentinel` container and volume, the same three networks.
  17:49:25Z sentinel `/data/seed` sha256 `484211ae…838c24`, equal to the
  Phase 0 record.
- `ship status -o json` for run 1's workloads (17:49Z), and what they
  serve:

  ```
  noted          web       running_unverified  restarts 0  GET /api/health → {"status":"ok","release":"local"}
  gate-postgres  postgres  healthy             restarts 0  check query → 1000|be085558892206685ba98ee641233a55
  ts-standin     db, studio healthy            restarts 0  GET /healthz → {"status":"ok","version":"dev","db":"ok"}
  ollama         ollama    running_unverified  restarts 0  GET /api/version → {"version":"0.33.3"}
  tradeoff-studio  never deployed, no services
  ```

  `interruption` and `recovery` `null` on all. Every container running,
  as `ship status` says.

#### R2: the decided `tradeoff-studio`, unedited, on host A — PASS

- Repository at `b3527c2`, `git status --porcelain` empty before and after
  (the only change under `.git` is the directory's mtime from the agent's
  own `git status`; `.git/index` unchanged). Nothing written into it.
- 17:49:45Z `ship secrets set --project tradeoff-studio --stdin --to core DB_PASSWORD`
  and `DB_ROOT_PASSWORD`, each exit 0, fresh values replacing run 1's.
- 17:49:51Z `ship push . --project tradeoff-studio --to core --dry-run`:
  excluded by default `.env (env_file)`, `.git (git_metadata)`,
  `.npmrc (credential_store)`, `node_modules (build_directory)`. With
  `--include .npmrc --include .git`: `Included by name: .git .npmrc`;
  excluded `.env`, `node_modules`; 1043 files, 8 413 957 bytes; `-o json`
  `included` `[".git",".npmrc"]`. Exit 0 each.
- 17:49:58Z `ship stop ts-standin --to core`: exit 0, `stop` succeeded,
  both services `stopped` (it held port 7450).
- Push 1, 17:50:07Z, `ship push . --project tradeoff-studio --to core --include .npmrc --include .git --wait -o json`:
  exit 3, stderr `Included by name: .git, .npmrc`. `compose config` passed
  (G-2's failure point in run 1); result `confirmation_required` in
  `validating`, two items (`services.db.cap_add`, `services.studio.ports[0]`
  0.0.0.0:7450), `deployment_id` null.
- Push 2, the same with `--confirm`, 17:50:15–17:50:55Z (40.0 s): exit 0,
  `succeeded`. Events: `interpolation gets the project's and the
  environment's secrets DB_PASSWORD, DB_ROOT_PASSWORD`; build lines
  `[context git] … transferring git: 5.00MB` and
  `COPY package.json pnpm-lock.yaml .npmrc .node-version ./`; `db` started,
  `Healthy`, then `studio` started; `db is healthy`, `studio is healthy`,
  endpoint `0.0.0.0:7450 (studio)`.
- 17:51:01Z `GET /healthz` → `{"status":"ok","version":"b3527c2","db":"ok"}`:
  the version is the repository's HEAD, read from `.git` in the build
  (run 1's stand-in answered `"dev"`). `GET /` 200.
- 17:51:14Z `ship remove ts-standin --confirm --to core`: exit 0, `remove`
  succeeded; its containers and network are gone, its named volume
  `…_studio-db` kept, as `remove` documents.

#### R3: `ship restart tradeoff-studio` — PASS

- 17:51:25–17:51:33Z `ship restart tradeoff-studio --to core -o json`:
  exit 0, `restart` succeeded. Operation events: `restarting db, studio
  in dependency order on the release serving now`; `studio` stopping,
  stopped 17:51:25.999; `db` stopping, stopped 17:51:27.494; `db`
  started 17:51:27.749, `Waiting`, `Healthy` 17:51:33.252; `studio`
  starting 17:51:33.255, started 17:51:33.406.
- Docker's own events on host A agree: `db start` 17:51:27.748,
  `db health_status: healthy` 17:51:32.824, `studio start` 17:51:33.403.
  Container ids unchanged; `State.StartedAt` db 17:51:27.63Z, studio
  17:51:33.26Z.
- The command returned when `studio` had started (health `starting`);
  17:51:34Z `GET /healthz` → `"status":"ok"`, `"db":"ok"`; 17:51:39Z
  `ship status`: both `healthy`, restarts 0. Run 1's G-3 reproduction
  (both started at once, app 500) did not recur.

#### R4: a push with no change — PASS (with finding G-4 from a probe)

- Container ids and `State.StartedAt` read on host A before and after
  each push.
- `tradeoff-studio`, 17:52:07–17:52:09Z, the same push as R2 push 2:
  exit 0, `succeeded`, new release `rel_…hkz5p`; `revision … unchanged`;
  build from cache; `db is unchanged; its containers, from release
  rel_…qn0x, are kept`, the same for `studio`; Compose `Running` for
  both. `db` `504501a5…` started 17:51:27.631883144Z and `studio`
  `86cdd5ce…` started 17:51:33.262935917Z, identical before and after.
  `/healthz` ok.
- `gate-postgres`, 17:53:02–17:53:03Z, `ship push <gate dir> --project gate-postgres --to core --wait -o json`
  (accepted by its `compose.confirm accept`): exit 0, `succeeded`,
  `postgres is unchanged; its containers, from release rel_…agg7q, are
  kept`. Container `c7ad79bb…`, started 2026-11-28T22:29:30.050708039Z,
  identical before and after. Check query before and after:
  `1000|be085558892206685ba98ee641233a55`. This was the first push of
  that project since the upgrade (its serving release was made by
  v0.0.3), and it was kept.
- P1 again: `tradeoff-studio` 2.00 s wall, `gate-postgres` 0.89 s
  (threshold 30 s).
- **Probe (not in the plan), throwaway Compose project `gate-keep` on
  host A,** one service with both `build: .` and `image: gate-keep:dev`,
  as `tradeoff-studio`'s `studio` has, busybox httpd on 127.0.0.1:18081.
  v1 pushed 17:53:19Z (exit 0), `GET` → `v1`. One file changed to `v2`,
  pushed 17:53:26Z: exit 0, `recording a new revision`, `web: built image
  sha256:73328d73…`, then `web is unchanged; its containers, from release
  rel_…f2c, are kept`. Compose then `Recreate`d the container (the image
  changed): new id `7b1821d1…`, `GET` → `v2`, but its
  `dev.ship.release` label is v1's release `rel_…f2c` while it runs the
  release `rel_…m05c` image. The serving content was right; Ship's
  record and log were not (G-4). Removed 17:53:53Z with `ship remove
  --confirm`, exit 0; its image `gate-keep:dev` stays, as `remove`
  keeps images.
- Related, observed: the image id in `studio: built image …` was
  `sha256:de4548fe…` at R2 push 2 and `sha256:8c355f65…` at the R4 push,
  for the same content (the running container's manifest `c2a0f2aa…` is
  the amd64 manifest under the current `tradeoff-studio:dev`).
  `de4548fe…` no longer resolves with `docker image inspect`. The host
  uses the containerd image store; that a cached rebuild yields a new
  index digest is inferred, not shown (A-5).

#### R5: GPU confirm text — PASS

- `compose.confirm` for `ollama` on `compute`: `ask` (host and project).
- 17:54:18Z `ship push <gate dir> --project ollama --to compute --wait -o json`
  without `--confirm`: exit 3, `confirmation_required` in `validating`,
  `deployment_id` and `release_id` null, `services` []. Three items; the
  device item reads `reserves host devices through a container runtime
  (capabilities gpu, driver nvidia, count all)`. The same in text output
  (exit 3). `count -1` appears in neither.
- Ollama container `82cbc84c…`, started 2026-11-28T22:29:16.546Z, identical
  before and after; `ship deployments ollama -o json` byte-identical before
  and after; `/api/version` 0.33.3.

#### R6: a one-off command — PASS

- 17:54:35Z `ship exec noted --to core -- node scripts/migrate.mjs`:
  exit 0; stdout `Notebooks and notes database is ready.`; stderr
  `ship exec: running \`node scripts/migrate.mjs\` in web (container …-web-1)`.
  The script is idempotent (`IF NOT EXISTS` throughout).
- The same with `-o json`: exit 0, two event lines and one result line,
  `status` `succeeded`, `exit_code` 0, `project`, `environment`,
  `service` `web`.
- A failing command, `-- node -e 'console.error(…); process.exit(7)'`:
  exit 7; its stderr line printed; `ship exec: failed (command_failed in
  deploying): the command exited 7` and the operation id. With `-o json`:
  exit 7, result `failed`, `command_failed`, `exit_code` 7.
- `-- /no/such/cmd`: exit 127, the OCI error printed, `command_failed`.
  `noted/nosuch`: exit 1, `not_found`, nothing run.
- `noted`'s container id and start time unchanged; `ship deployments
  noted` unchanged (exec is not a deployment); `/api/health` ok.

#### R7: `--to` on every client command — PASS

- 17:54:50Z, for `core` and for `compute`, each with `--to` and `-o json`:
  `host`, `projects`, `status`, `deployments`, `logs --tail 3`,
  `settings get publish.address`, `settings get compose.confirm --project`,
  `settings get recovery.restart`, `vars list --project`,
  `secrets list --project`. All exit 0; each answered from the named
  host (`core`: 8 CPUs and host A's projects; `compute`: 16 CPUs and
  `ollama` only). `ship host --to nowhere`: exit 2,
  `no target named \`nowhere\``.
- `ship open --to core --no-browser` and `--to compute`: each printed a
  127.0.0.1 URL and `forwarding to the daemon on … over ssh`;
  `GET /api/v1/host` through it 200; stopped with SIGINT after 8 s,
  exit 0.
- Used with `--to` elsewhere in this run: `push`, `stop`, `restart`,
  `remove`, `exec`, `secrets set`. Not run with `--to` in this run:
  `start`, `redeploy`, `vars set|unset`, `secrets unset`, `settings set`.
- The current target stayed `compute` and the client config file's md5
  was identical at the start and the end of the run.

#### R8: scenario 10 again — PASS

- 17:55:28–17:55:30Z the same inventory as R1. Every container, network
  and volume without Ship's labels is identical, field for field, to
  R1's: host A `bridge`, `host`, `none`; host B those three and
  `ship-gate-sentinel` (container and volume). Sentinel `/data/seed`
  sha256 `484211ae…838c24`, unchanged.
- Ship's own objects that changed on host A: `ts-standin`'s containers
  and network removed (its volume kept); `tradeoff-studio`'s two
  containers, network and volume `…_studio-db` created. `noted`,
  `gate-postgres` and Ollama containers identical apart from the health
  log. Images: `gate-keep:dev` added; the tag `tradeoff-studio:dev` moved
  from `97a5829c…` (built by Ship for the stand-in in run 1; the host had
  no such image before run 1) to `8c355f65…`. Listeners unchanged.

#### R9: scenario 11 again — PASS

- Compared by key paths and value types with run 1's comparator (arrays
  merged, `null` allowed where the fixture has a value). All match:
  `host.json` (4: both targets, R1 and R7); `projects.json` (3);
  `status.json` (11: noted, gate-postgres, ts-standin before and after
  its removal, ollama, tradeoff-studio after R2 and after R3, gate-keep,
  R7 on both targets); `status-never-deployed.json` (tradeoff-studio at
  R1); `deployments.json` (4); `logs.jsonl` (2);
  `push-wait-succeeded.jsonl` (5); `push-wait-failed.jsonl` (2: R2 push 1,
  R5); `exec-succeeded.jsonl` and `exec-failed.jsonl` (R6), the new
  feat-0002 fixtures. Controls: `status.json` against `projects` output,
  `exec-succeeded.jsonl` against a push stream, and `status.json` against
  a never-deployed status each reported as different.
- Every `--wait -o json` and `exec -o json` stream (9) ends with exactly
  one `"type":"result"` line. Every timestamp is ISO 8601 UTC with
  milliseconds.
- Not produced: `status-interrupted.json` and `status-recovery-failed.json`
  (no daemon kill, no reboot in this run).
- **Secrets:** this run's two values (and run 1's four) were searched
  (`grep -rlF`) in 139 captured files: every stream and `-o json`
  output, text outputs, the dry runs, the daemon journals of both hosts
  since the daemons started (17:21Z), `docker history --no-trunc` and
  `docker image inspect` of all 17 Ship-labelled images on host A (the
  two built in this run included), and over the daemon socket: every
  operation of this run (23 ids) with its events and deployment, and
  `status`, `deployments`, `secrets`, `vars`, `logs` of five projects on
  host A and of `ollama` on host B. Found in none. Positive control: both
  values are found in the R8 `docker inspect` of host A's containers
  (the `tradeoff-studio` services that received them), as
  `ship secrets set --help` documents. Files under `/var/lib/ship` were
  not read (root only).

### Run 2 findings

| Id | Finding | Proposed severity | Offending slice | Filed as |
|---|---|---|---|---|
| G-4 | A built service that also names its own `image:` is judged unchanged even when its source changed. Only services without `image:` get a content tag (`crates/ship-daemon/src/compose_import.rs:594`–`598`); `comparable` drops `build` (`crates/ship-daemon/src/deploy.rs:892`–`902`), so its `compose config` entry is the same in every release and `unchanged` keeps it (`deploy.rs:878`). Expected (fix-0013 goal): a service whose image content changed is recreated and carries the new release. Actual (probe `gate-keep`, R4): `web is unchanged; its containers, from release rel_…f2c, are kept`; Compose recreated it anyway because the image changed; the new container serves the new content and carries the old release's label, and the release records it as kept. This is the decided workload's shape (`studio`: `build` plus `image: tradeoff-studio:dev`), so each code change to it would be logged and recorded this way. The Compose-named tag is also moved by every build, so the previous release's files name new content; what a failed deployment's undo would bring back for such a service was not tested | P2 | fix-0013 | the Human |
| A-5 | The id in `<service>: built image …` differs between pushes for the same content (`de4548fe…` at R2, `8c355f65…` at R4), and the first no longer resolves. Cause inferred: containerd image store, a cached rebuild yields a new index digest | advisory | fix-0013 / ws-1.8 | — |

### Run 2 status

| # | Check | Verdict |
|---|---|---|
| R1 | Versions and inventory | PASS |
| R2 | `tradeoff-studio` unedited, pushed and serving | PASS (`ts-standin` stopped first, then removed) |
| R3 | `ship restart` in dependency order | PASS |
| R4 | No-change push keeps containers; P1 | PASS for both projects (2.00 s, 0.89 s); probe found G-4 |
| R5 | GPU confirm text `count all` | PASS |
| R6 | One-off command | PASS |
| R7 | `--to` on every client command | PASS (read commands on both targets; `start`, `redeploy`, `vars set/unset`, `secrets unset`, `settings set` not run with `--to`) |
| R8 | Objects Ship did not create unchanged | PASS |
| R9 | JSON matches fixtures; no test secret in output | PASS; `status-interrupted.json`, `status-recovery-failed.json` not produced |

Not flipped. The verdict is the Human's, and G-4 needs a decision.

Left on the hosts: on A, `tradeoff-studio` running (`0.0.0.0:7450`,
`db` and `studio` healthy, the two secrets of this run set, its volume
`…_studio-db`); `noted`, `gate-postgres` running as before;
`ts-standin` removed (volume, release files, images kept); `gate-keep`
removed (records, release files and image `gate-keep:dev` kept). On B,
`ollama` running, not redeployed. Daemons (`NRestarts=0`, PIDs
unchanged), units and Docker untouched.

### Verdict (the Human, 2026-11-30)

**PASS.** Decided by the Human on 2026-11-30, after run 2 and with
v0.0.5-rc.2 installed on both gate hosts and the laptop.

- Run 2 passed R1 to R9 on v0.0.5-rc.1. Its finding G-4, and the undo
  defect found behind it, were fixed by `fix-0016`, which also added the
  `--to` tests for the write commands run 2 had not exercised.
- v0.0.5-rc.2 is rc.1 plus `fix-0016`. The Human decided there is no gate
  rerun on rc.2; its evidence is the slice's tests and the release
  workflow.
- Not observed on a gate host, on the Human's decisions: recovery after a
  reboot with v0.0.5 (no reboot in run 2), the two-day soak, a P3 memory
  bound. A-5 stays an advisory.
- The Human marked this slice coded and reviewed by hand; there was no
  separate reviewer session.

Release: v0.0.5, on the commit of v0.0.5-rc.2.
