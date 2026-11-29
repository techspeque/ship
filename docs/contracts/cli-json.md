# CLI JSON contract

What scripts and Gaia may depend on (ADR-0004 rule 2). Status: **provisional
until Phase 5**; every change before then is a deliberate edit to a fixture
in `crates/ship/tests/fixtures/`. After v1.0 a shape changes only with a
major version.

Nothing outside this list is for machines: text output, the UI and the HTTP
API may change at any time.

## Commands and fixtures

| Command | Output | Fixture | Since |
|---|---|---|---|
| `ship host -o json` | one object | `host.json` | Phase 0 |
| `ship projects -o json` | one object | `projects-empty.json`, `projects.json` | Phase 0; `environments` since Phase 1 |
| `ship status PROJECT -o json` | one object | `status.json`, `status-never-deployed.json`, `status-interrupted.json`, `status-recovery-failed.json` | Phase 1 |
| `ship deployments PROJECT -o json` | one object, newest first | `deployments.json` | Phase 1 |
| `ship logs PROJECT[/SERVICE] -o json` | one object per line | `logs.jsonl` | Phase 1 |
| `ship push --wait -o json` | one object per line, the last with `"type": "result"` | `push-wait-succeeded.jsonl`, `push-wait-failed.jsonl` | Phase 1 |
| `ship exec PROJECT[/SERVICE] -o json -- COMMAND…` | one object per line, the last with `"type": "result"` | `exec-succeeded.jsonl`, `exec-failed.jsonl` | Phase 1 (feat-0002) |

The four Phase 1 fixtures were written before the code, on 2026-11-27, to
fix the shapes Gaia's adapter is planned against. The Phase 1 slices make
the output match them or change them on purpose.

`projects.json` was added on 2026-11-28 (phase-1-ws-1.11): each project
gains `environments`, each with its `desired_state` and `status`, the
overall status of its services as Docker reports them now (the one most
in need of attention: `unknown`, `failed`, `unhealthy`, `starting`,
`paused`, `stopped`, `running_unverified`, `healthy`), `null` when it has
no service.

`ship status`'s `last_deployment` is the deployment serving now, the
latest that succeeded, so a later failure leaves it visible; before any
success it is the latest deployment, whatever its result. `ship
deployments` lists every deployment, failures included.

On 2026-11-28 (phase-1-ws-1.12) `status.json` and `deployments.json`
gained, on purpose:

- `action` on every deployment and on `last_deployment`: `deploy`, or
  `remove` for `ship remove`, which is recorded in the same history. A
  removal names the revision that was serving, has `release_id: null`,
  `previous_release_id` the release it took down, and result `succeeded`.
  After a removal `last_deployment` is the removal until
  `ship push --recreate` deploys again.
- `desired_state` on every service of `ship status`: `running`, or
  `stopped` after `ship stop PROJECT/SERVICE`. The environment's
  `desired_state` wins when it is `stopped` or `removed`; a service's
  `status` derives from the one that applies, so a service stopped on
  purpose is `stopped`, never `failed`.

On 2026-11-28 (phase-1-ws-1.14) `status.json` gained `interruption`, on
purpose, with the new fixture `status-interrupted.json`. It is `null`
unless a daemon restart cut a deployment short in `deploying` or
`verifying` and nothing has succeeded since. The daemon takes no Docker
action when it starts again (ADR-0006 rule 11), so by then the new
containers may already run in place of the old: `services` shows what
Docker runs, `last_deployment` stays the last one that succeeded, and
`interruption` names the deployment, its operation, the release it was
bringing up (`null` if none was recorded), the `phase` it was cut short
in, and `command`, the command that puts it right: `ship redeploy
PROJECT`, which deploys the last good revision again; `ship push
--project PROJECT` when nothing ever succeeded; `ship push --project
PROJECT --recreate` when the environment was being recreated after a
removal. `--env E` is added outside `development`. A deployment cut short
in `building` or `preparing` changed nothing in Docker: the previous
release still serves, it shows as `interrupted` in `ship deployments`,
and `interruption` stays `null`.

On 2026-11-29 (feat-0004) `status.json` gained `recovery`, on purpose,
with the new fixture `status-recovery-failed.json`. It is `null` unless
the daemon's own restart after a boot gave up and no operation on the
environment has ended since. When the daemon starts and finds a service
that Docker started (at a host boot or an Engine restart, with no daemon
watching) before the service it depends on was ready, and that is failing
now, it restarts that service in dependency order on the release serving,
as one operation of kind `recover` (ADR-0006 rule 11). It tries a bounded
number of times; if the service still fails, `recovery` names that
operation (`operation_id`), what it tried and found (`message`, the
operation's failure message) and `command`, `ship restart PROJECT`
(`--env E` outside `development`), to run once the cause is fixed. A
`recover` that worked leaves `recovery` `null`; its operation and an
audit event by `daemon` record it.

The address `192.0.2.10` in the fixtures is a documentation example
(RFC 5737) standing for the host's configured publish address
(`publish.address`): the tailnet address under `auto` when the host is on
a tailnet, else `127.0.0.1`, or the address fixed with `ship settings set
publish.address ADDR`.

## Rules for every shape

- Ids are strings with a type prefix. Timestamps are ISO 8601, UTC, with
  milliseconds.
- A field with no value is `null`. Fields are never left out.
- A reader must ignore fields it does not know and must not fail on an enum
  value it does not know.
- `status.json` keeps three things apart (ADR-0006): `environment.desired_state`
  is what was asked for, `last_deployment.result` is what the last deployment
  did, and `services[].status` is what Docker reports now.
- `endpoints` lists only addresses that exist. With no route it is `[]`.
- No secret value appears in any output.

## `ship push --wait`

Progress lines have `"type": "event"` and an increasing `sequence`. Exactly
one `"type": "result"` line follows, and it is the last line on stdout. With
`-o text` the same information is printed for people and the exit codes are
the same.

`--include PATH`, repeatable, sends a path that is excluded by default or
ignored (ADR-0005 rule 2), for that push only. The names are printed to
stderr as `ship push: Included by name: …` under `-o json`, and stdout keeps
the shape above. A name that is outside the tree or not in it fails with
exit 1 before anything is sent.

### Exit codes

| Code | Name | Meaning | Previous release |
|---|---|---|---|
| 0 | `succeeded` | Deployed and met its verification criteria | replaced |
| 1 | `failed` | The upload, build, deployment or verification failed; `failure` names the phase and a stable code | untouched |
| 2 | `usage` | Bad flags or arguments | untouched |
| 3 | `confirmation_required` | The Compose file needs an operator's confirmation (ADR-0008 rule 2) and none was given: no terminal, no `--confirm`, and no `compose.confirm accept` setting on the host; or the environment was removed and the push has no `--recreate` (the message starts `the environment was removed` and names the volumes that would be reattached). Nothing is deployed | untouched |
| 90 | `daemon_unreachable` | No daemon answered on the target | untouched |
| 91 | `version_mismatch` | Client and daemon API versions are incompatible | untouched |
| 92 | `docker_unavailable` | The host's Docker Engine or Compose is unreachable or unsupported | untouched |
| 93 | `interrupted` | The daemon stopped during the operation; it is never resumed | untouched if it stopped before `deploying`; else possibly replaced in part, and `ship status` names the command that puts it right |
| 94 | `connection_lost` | The client lost the daemon while waiting; the operation continues and can be followed by its id | unknown |
| 99 | `internal` | Any other Ship failure | untouched |

Codes 90 to 99 are Ship's own failures. Code 1 is a failure of what was
pushed. A caller that retries should retry only on 90 and 94.

## Lifecycle commands

`ship start|stop|restart PROJECT[/SERVICE]` and `ship redeploy|remove
PROJECT`, each one operation followed to its end (phase-1-ws-1.12). Their
`-o json` is the operation as it ended (`OperationView`, the shape
`GET /api/v1/operations/{id}` answers); it is not a contract shape yet.
Exit codes: 0 done; 1 the action failed or was refused (a removed
environment, a stopped environment for one service, nothing deployed, an
unknown project or service); 2 usage, including `redeploy` or `remove`
with `/SERVICE`, refused before anything is sent because a release and a
Compose project cover the whole environment; 3 `remove` with no terminal
and no `--confirm`, nothing sent; 90, 92, 93 and 94 as for `ship push`.

- `stop` records the stop first, so nothing in Ship starts it again until
  `start`; a deployment (`push`, `redeploy`) asks for everything running
  and so starts a stopped environment or service.
- `restart` restarts the containers of the release serving now and skips
  services stopped on purpose; `redeploy` deploys the serving revision
  again with the options it was deployed with and the config stored now.
- `remove` runs `compose down`, never with volumes: containers and
  networks go, every named volume, the release files and the history
  stay. A removed environment refuses `start`, `stop`, `restart` and
  `redeploy`, and only `ship push --recreate` brings it back, as the same
  environment with its volumes reattached.
- Docker's restart policy decides what happens after a host reboot: the
  `unless-stopped` policy Ship gives a Dockerfile project keeps a stopped
  container stopped; a Compose file that asks for `restart: always` is
  started again by Docker itself at boot, and `ship status` then shows it
  running under desired `stopped`.
- Docker starts every container at a boot at once, whatever `depends_on`
  says. When the daemon starts after that, a service that came up failing
  because its dependency was not ready yet is restarted in dependency
  order (a `recover` operation, above). `ship settings set
  recovery.restart off [--project P]` turns that off; `on` is the default.

## `ship exec`

`ship exec PROJECT[/SERVICE] [--env E] -- COMMAND [ARG...]` runs one
command in a running container of a service (feat-0002, 2026-11-29), for a
migration say. `PROJECT` alone is the only service of a project that has
one. The words after `--` are the command's, passed to it as they are:
never to Docker, never through a shell. There is no TTY and no stdin, and
the container's own user, environment and working directory are used. It
never starts a new container.

It is an operation of kind `exec` on the environment's lock: it waits for an
operation in flight on the environment, and a deployment waits for it. It is
recorded as the operation, its events and log, and one audit event (action
`exec`, the service, the command redacted); it is not a deployment, so
`ship deployments` and `ship status` do not show it. Refused, running
nothing: a removed or stopped environment, a service stopped on purpose or
with no running container. The command may run up to the host's build
timeout; past it Ship stops waiting and fails `command_failed`, and the
process may still run in the container.

With `-o text` the command's output is printed on stdout as it comes, its
stdout and stderr merged in the order received; Ship's own lines (what it
runs where, a failure, the operation id) go to stderr. With `-o json`,
`"type": "event"` lines (the operation's events, the terminal one left out)
and exactly one last `"type": "result"` line: `operation_id`, `status`,
`failure`, `project {id, slug}`, `environment {id, name}`, `service {id,
name}` and `exit_code`, the command's exit code, `null` when it did not run
to an exit. Before the daemon answered, the ids are `null` and `failure.code`
is the exit code's name, as for `ship push`.

Exit status: **the command's own exit code** when it ran to an exit (0 to
255), so a script can use `ship exec` as it would the command. When it did
not: 1 refused or failed before it ran (also an unknown project or service,
or several services and no `/SERVICE`) or ran past the timeout; 2 usage
(no `--`, no command); 90, 91, 92, 93, 94 and 99 as for `ship push`. A
command may itself exit 1 or 90 to 99; `exit_code` in `-o json` tells the
two apart.
