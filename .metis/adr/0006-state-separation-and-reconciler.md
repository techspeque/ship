---
type: adr
id: 0006
title: Desired, deployed and observed state are separate; the reconciler observes first and repairs only when told
status: proposed
date: 2026-11-24
phase: 1
---

# ADR-0006: Desired, deployed and observed state are separate; the reconciler observes first and repairs only when told

> Phase: 1 | Status: proposed | Date: 2026-11-24
> Decision drivers: goal 2; tools in this space routinely report "deployed" for an app that is crash-looping.

## Context

Three different facts get collapsed into one status badge: what the operator
asked for, what the last deployment attempt achieved, and what Docker
reports this second. When they are one field, a successful `compose up`
reads as a healthy app, a manual `docker stop` reads as a failure, and an
unreachable Docker reads as everything being down.

A reconciler that acts on a collapsed state fights the operator and, at
worst, cleans up things it should not.

## Decision

Store the three separately and show disagreement as disagreement. SQLite is
the authority on intent; Docker is the authority on what is running. The
reconciler's default is to observe and report.

### Rules this decision implies:

1. Desired state is `running`, `stopped` or `removed`, set only by an operator action. A failed deployment does not change it.
2. Service status is one of `healthy`, `running_unverified`, `starting`, `unhealthy`, `failed`, `stopped`, `paused`, `unknown`. `healthy` requires a passing health check. An exited container in an environment whose desired state is `stopped` is `stopped` whatever its exit code; `paused` was added and this was stated on 2026-11-27 (Phase 1 plan).
3. A Compose subprocess exiting 0 proves nothing about health.
4. Docker unreachable sets `unknown` and blocks all corrective action.
5. Recovery policy is per environment: `observe_only` (default) or `repair_safe_drift` (Phase 3, opt-in).
6. An environment stopped through Ship is never restarted. Simple process restarts are left to Docker's restart policy.
7. Repair retries are capped with backoff and a cooldown; a crash loop cannot become a rebuild loop.
8. The reconciler takes the environment's mutation lock and never races a deployment.
9. It never deletes or recreates a volume, never touches unlabelled objects, and flags anything ambiguous for the operator.
10. `restart`, `redeploy`, `update` and `rollback` are distinct: only the last two change the pinned release.
11. On daemon start, in-flight operations are marked `interrupted` and state is rebuilt from labelled Docker objects. The daemon takes no Docker action when it starts, with one exception, amended on 2026-11-29 (feat-0004) after the Human's decision of 2026-11-28 (Phase 1 gate finding G-3): Docker starts every container at a host boot or Engine restart at once, whatever `depends_on` says, and a service whose start-up needs its dependency comes up failing. The daemon then restarts such a service, and only under all of these limits:
    - only a container started after the last moment a daemon was watching its environment (its last observation, or the end of its latest operation), so an ordinary daemon restart does nothing;
    - only a service, desired `running` in an environment desired `running`, with a `depends_on` entry, failing now (unhealthy, exited non-zero, dead), every dependency desired `running` and meeting its condition; a service with no health check that keeps running is not touched, and one Docker is restarting under its restart policy is left to it (rule 6);
    - only Ship's own containers, all on the release already serving: never a new release, a build, `up` or a change of desired state; `compose stop` then `compose start` of those services, which honours `depends_on`;
    - never while a deployment is interrupted (status names `ship redeploy` then) or Docker is unreachable (rule 4);
    - as one `recover` operation on the environment's lock (rule 8), recorded as the daemon's in its events and its audit event;
    - a bounded number of attempts with a backoff (rule 7), after which it stops and `ship status` says what it tried;
    - off when the operator sets `recovery.restart off` for the host or the project.

## Consequences

### Positive
- The UI and CLI never claim more than Ship knows.
- Manual Docker use alongside Ship is safe and visible.
- The destructive failure modes are ruled out by construction.

### Negative
- More states to model, test and explain.
- With `observe_only`, a drifted app stays drifted until someone acts.

### Neutral
- Phase 1 needs only observation and restart recovery; the repair loop is later. The one restart rule 11 allows at a daemon start is not that loop: it acts once per start, on what Docker started out of order, and nothing else.

## Alternatives Considered

| Option | Pros | Cons | Why rejected |
|---|---|---|---|
| Single status field | Simple | Lies under every failure above | The point of the product |
| Always-repair reconciler | Self-healing | Fights the operator; risk to data | Safety |
| No reconciler | Least code | State goes stale after reboot | Needed for restart recovery |

## References

- ADR-0001, ADR-0007, ADR-0011
