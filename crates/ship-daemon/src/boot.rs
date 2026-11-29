//! What a daemon start does about services Docker started too early while
//! no daemon was watching (feat-0004; ADR-0006 rule 11, its one exception).
//!
//! At a host boot, or a restart of the Docker Engine, Docker starts every
//! container with a restart policy at once, whatever `depends_on` says. A
//! service whose start-up needs its dependency then comes up failing and
//! stays so (gate finding G-3). This module restarts such a service, in
//! dependency order, on the release already serving, and nothing else.
//!
//! **A boot is told from an ordinary daemon restart by when the containers
//! started.** Before anything observes, [`start`](crate::start) reads each
//! environment's *watched mark* ([`watched_marks`]): the later of its last
//! recorded observation and the last change of its latest finished
//! operation. A container that started after the mark was started while no
//! daemon was watching. After an ordinary daemon restart every container
//! started before it (the observer records every 30 s, and an operation
//! that starts containers ends after them), so nothing is done.
//!
//! A service is restarted only when [`assess`] finds it a candidate: the
//! environment and the service desired `running`, every Ship container of
//! the environment on the serving release, a `depends_on` entry, a
//! container started after the mark, failing now (unhealthy, exited
//! non-zero, dead), and each dependency desired `running` and meeting its
//! condition. `restarting` is Docker's restart policy at work and is left to
//! it; `starting` and `created` are waited for, up to the settle window. A
//! service with no health check that stays `running` is not touched. On
//! top: nothing while a deployment is interrupted, nothing while Docker is
//! unreachable, nothing when `recovery.restart` is `off`.
//!
//! The restart is one `recover` operation on the environment's lock,
//! started by the daemon and audited as `daemon`: `compose stop` then
//! `compose start` of the candidates only ([`crate::lifecycle`]), which
//! waits for each dependency's condition; never `up`, a build or a new
//! release, and desired state does not change. It is tried
//! [`Settings::attempts`] times; then the operation fails
//! `health_check_failed` and `ship status` shows it
//! ([`crate::status::recovery`]) until another operation on the
//! environment ends.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use ship_core::api::{RECOVER_KIND, RECOVERY_RESTART_KEY};
use ship_core::{
    ContainerState, DesiredState, EnvironmentId, ErrorCode, HealthCheck, Observation,
    OperationPhase, ReleaseId, Timestamp,
};
use ship_docker::{ComposeProject, ContainerObservation, Dependency, Selector};
use ship_store::{Environment, NewAuditEvent, Project, Service, Store, StoreError};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::deploy::{Carried, Deployer, docker_failure};
use crate::lifecycle::{Step, condition_met, describe, serving, start_in_order, step};
use crate::queue::{Context, JobFailure, Queue, Submission};
use crate::settings::{DAEMON, OFF};

/// How long and how often the daemon waits and tries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Longest it waits for services Docker is still starting, before
    /// deciding and after each restart.
    pub settle: Duration,
    /// Time between two looks at the containers while waiting.
    pub poll: Duration,
    /// Most restarts of one environment per daemon start.
    pub attempts: u32,
    /// Wait between two restarts.
    pub backoff: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            settle: Duration::from_secs(180),
            poll: Duration::from_secs(2),
            attempts: 3,
            backoff: Duration::from_secs(15),
        }
    }
}

/// For each environment, the last moment a daemon was watching it: the
/// later of its services' last observation and the last change of its
/// latest finished operation. An environment never observed nor operated
/// on has none and is left alone.
pub async fn watched_marks(
    store: &Store,
) -> Result<BTreeMap<EnvironmentId, Timestamp>, StoreError> {
    let mut marks = BTreeMap::new();
    for project in store.list_projects().await? {
        for env in store.list_environments(project.id).await? {
            let observed = store
                .list_observations(env.id)
                .await?
                .iter()
                .map(|o| o.observed_at)
                .max();
            let operated = store
                .list_operations(env.id)
                .await?
                .iter()
                .find(|o| o.phase.is_terminal())
                .map(|o| o.updated_at);
            if let Some(mark) = observed.max(operated) {
                marks.insert(env.id, mark);
            }
        }
    }
    Ok(marks)
}

/// What [`assess`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Assessment {
    /// The services to restart, by name, sorted.
    pub restart: Vec<String>,
    /// A service or dependency that bears on the decision is still being
    /// started by Docker (`created`, `restarting`, health `starting`).
    pub waiting: bool,
    /// A Ship container of the environment carries another release than
    /// the one serving: nothing is decided.
    pub other_release: bool,
    /// Failing services left alone because a dependency is not desired
    /// `running` or does not meet its condition, or because a restart would
    /// also touch a replica that is not itself late and failing, with why.
    pub blocked: Vec<String>,
}

/// How a container stands for the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Failing,
    Waiting,
    Fine,
}

fn standing(observation: &Observation) -> Standing {
    match observation {
        Observation::DockerUnreachable => Standing::Waiting,
        Observation::Reachable {
            container, health, ..
        } => match (container, health) {
            (ContainerState::Running, HealthCheck::Failing) => Standing::Failing,
            (ContainerState::Running, HealthCheck::Starting) => Standing::Waiting,
            (ContainerState::Exited { exit_code }, _) if *exit_code != 0 => Standing::Failing,
            (ContainerState::Dead, _) => Standing::Failing,
            (ContainerState::Created | ContainerState::Restarting, _) => Standing::Waiting,
            _ => Standing::Fine,
        },
    }
}

/// The rule (module documentation) applied to what Docker reports now.
/// `deps` and `containers` are the environment's, as read from Docker with
/// Ship's labels; `carried` says which release each service's containers
/// carry under the one serving (fix-0013); `mark` the watched mark.
pub fn assess(
    env: &Environment,
    services: &[Service],
    deps: &BTreeMap<String, Vec<Dependency>>,
    containers: &[ContainerObservation],
    carried: &Carried,
    mark: Timestamp,
) -> Assessment {
    let mut out = Assessment::default();
    if env.desired_state != DesiredState::Running {
        return out;
    }
    let expected = |c: &ContainerObservation| match c.compose_service.as_deref() {
        Some(name) => carried.of(name),
        None => carried.release(),
    };
    if containers.iter().any(|c| c.labels.release != expected(c)) {
        out.other_release = true;
        return out;
    }
    let of = |name: &str| -> Vec<&ContainerObservation> {
        containers
            .iter()
            .filter(|c| c.compose_service.as_deref() == Some(name))
            .collect()
    };
    let running = |name: &str| {
        services.iter().any(|s| {
            s.name == name
                && DesiredState::effective(env.desired_state, s.desired_state)
                    == DesiredState::Running
        })
    };
    for service in services {
        let name = service.name.as_str();
        let Some(needs) = deps.get(name).filter(|d| !d.is_empty()) else {
            continue;
        };
        if !running(name) {
            continue;
        }
        // Every replica is judged on its own: late and failing must hold of
        // the same container, and `compose stop` stops all of them, so the
        // service is restarted only when each replica is (f-062).
        let ours = of(name);
        let late = |c: &ContainerObservation| c.started_at.is_some_and(|t| t > mark);
        if !ours.iter().any(|c| late(c)) {
            continue;
        }
        if ours
            .iter()
            .any(|c| standing(&c.observation) == Standing::Waiting)
        {
            out.waiting = true;
            continue;
        }
        let candidate =
            |c: &ContainerObservation| late(c) && standing(&c.observation) == Standing::Failing;
        if !ours.iter().any(|c| candidate(c)) {
            continue;
        }
        if !ours.iter().all(|c| candidate(c)) {
            out.blocked.push(format!(
                "{name}: not every replica was started while no daemon was watching and is \
                 failing, and a restart would stop them all"
            ));
            continue;
        }
        let mut why = None;
        for dep in needs {
            let theirs = of(&dep.service);
            let observed = theirs.first().map(|c| &c.observation);
            if !running(&dep.service) {
                why = Some(format!("{} is not desired running", dep.service));
                break;
            }
            if theirs
                .iter()
                .any(|c| standing(&c.observation) == Standing::Waiting)
            {
                out.waiting = true;
                why = Some(String::new());
                break;
            }
            if !condition_met(&dep.condition, observed) {
                why = Some(format!(
                    "{} does not meet {} ({})",
                    dep.service,
                    dep.condition,
                    describe(observed)
                ));
                break;
            }
        }
        match why {
            None => out.restart.push(name.to_owned()),
            Some(w) if w.is_empty() => {}
            Some(w) => out.blocked.push(format!("{name}: {w}")),
        }
    }
    out.restart.sort();
    out
}

/// The environment as the rule needs it, when the daemon may act on it:
/// desired `running`, a release serving, no deployment interrupted since,
/// `recovery.restart` not `off`. `None` otherwise, with why logged.
async fn eligible(
    store: &Store,
    id: EnvironmentId,
) -> Result<Option<(Project, Environment, ReleaseId)>, StoreError> {
    let env = store.get_environment(id).await?;
    if env.desired_state != DesiredState::Running {
        return Ok(None);
    }
    let project = store.get_project(env.project_id).await?;
    let deployments = store.list_deployments(env.id).await?;
    let Some(release) = serving(&deployments).and_then(|d| d.release_id) else {
        return Ok(None);
    };
    if crate::status::interruption_candidates(&deployments)
        .next()
        .is_some()
    {
        tracing::info!(environment = %env.id,
            "a deployment is interrupted; the daemon restarts nothing there");
        return Ok(None);
    }
    let setting = store
        .effective_setting(project.id, RECOVERY_RESTART_KEY)
        .await?;
    if setting.is_some_and(|s| s.value == OFF) {
        tracing::info!(environment = %env.id, "recovery.restart is off");
        return Ok(None);
    }
    Ok(Some((project, env, release)))
}

/// One look at the environment's containers: the rule's verdict, or
/// `None` when Docker could not be read.
async fn look(
    d: &Deployer,
    env: &Environment,
    release: ReleaseId,
    mark: Timestamp,
) -> Result<Option<Assessment>, StoreError> {
    let services = d.store().list_services(env.id).await?;
    let selector = Selector::environment(env.id);
    let (deps, containers) = match (
        ship_docker::dependencies(d.docker(), &selector).await,
        ship_docker::containers(d.docker(), &selector).await,
    ) {
        (Ok(deps), Ok(containers)) => (deps, containers),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(environment = %env.id, error = %e,
                "could not read the containers; the daemon restarts nothing while Docker does not answer");
            return Ok(None);
        }
    };
    Ok(Some(assess(
        env,
        &services,
        &deps,
        &containers,
        &Carried::read(d.state_dir(), release),
        mark,
    )))
}

/// Starts the check of every environment in `marks`, each on its own; the
/// returned receiver turns `true` once every check, and any `recover`
/// operation it started, has ended.
pub fn spawn(
    queue: Queue,
    deployer: Arc<Deployer>,
    marks: BTreeMap<EnvironmentId, Timestamp>,
    settings: Settings,
) -> (JoinHandle<()>, watch::Receiver<bool>) {
    let (done, checked) = watch::channel(false);
    let task = tokio::spawn(async move {
        let checks = marks.into_iter().map(|(env, mark)| {
            let queue = queue.clone();
            let deployer = Arc::clone(&deployer);
            async move {
                if let Err(e) = check(&queue, &deployer, env, mark, settings).await {
                    tracing::error!(environment = %env, error = %e,
                        "the check after the daemon start failed");
                }
            }
        });
        futures_util::future::join_all(checks).await;
        let _ = done.send(true);
    });
    (task, checked)
}

/// Waits for `env` to settle, and submits a `recover` operation when the
/// rule finds a service to restart; then waits for it to end.
async fn check(
    queue: &Queue,
    d: &Arc<Deployer>,
    id: EnvironmentId,
    mark: Timestamp,
    settings: Settings,
) -> Result<(), StoreError> {
    let deadline = tokio::time::Instant::now() + settings.settle;
    let restart = loop {
        let Some((_, env, release)) = eligible(d.store(), id).await? else {
            return Ok(());
        };
        let over = tokio::time::Instant::now() >= deadline;
        match look(d, &env, release, mark).await? {
            Some(a) if a.other_release => {
                tracing::warn!(environment = %env.id,
                    "containers of another release than the serving one; the daemon restarts nothing");
                return Ok(());
            }
            Some(a) if !a.waiting || over => {
                for b in &a.blocked {
                    tracing::warn!(environment = %env.id, service = %b,
                        "a service Docker started too early is failing, and the daemon leaves it alone");
                }
                break a.restart;
            }
            None if over => return Ok(()),
            _ => {}
        }
        tokio::time::sleep(settings.poll).await;
    };
    if restart.is_empty() {
        return Ok(());
    }
    let key = format!("recover-{id}-{}", mark.unix_millis());
    let deployer = Arc::clone(d);
    let submitted = queue
        .submit(
            Submission {
                idempotency_key: &key,
                kind: RECOVER_KIND,
                environment_id: Some(id),
            },
            move |ctx: Context| async move { recover(&ctx, &deployer, id, mark, settings).await },
        )
        .await;
    let operation = match submitted {
        Ok(s) => s.operation.id,
        Err(e) => {
            tracing::error!(environment = %id, error = %e, "the restart was not queued");
            return Ok(());
        }
    };
    tracing::warn!(environment = %id, operation = %operation, services = %restart.join(", "),
        "Docker started services before their dependencies were ready; restarting them in dependency order");
    loop {
        if d.store()
            .get_operation(operation)
            .await?
            .phase
            .is_terminal()
        {
            return Ok(());
        }
        tokio::time::sleep(settings.poll).await;
    }
}

/// The `recover` job. See the module documentation.
async fn recover(
    ctx: &Context,
    d: &Deployer,
    id: EnvironmentId,
    mark: Timestamp,
    settings: Settings,
) -> Result<(), JobFailure> {
    let store = d.store();
    let Some((project, env, release)) = eligible(store, id).await? else {
        ctx.log("the environment changed before the restart ran; nothing to do")
            .await?;
        return Ok(());
    };
    let detail = json!({
        "environment": env.name.as_str(),
        "cause": "Docker started services while no daemon was watching",
        "watched_until": mark,
        "release_id": release,
    })
    .to_string();
    store
        .append_audit_event(&NewAuditEvent {
            actor: DAEMON,
            action: RECOVER_KIND,
            target: &env.id.to_string(),
            detail: Some(&detail),
        })
        .await?;
    let compose = ComposeProject::new(env.id);
    let mut tried: BTreeSet<String> = BTreeSet::new();
    let mut attempts = 0u32;
    loop {
        let (a, containers) = settled(d, &env, release, mark, settings).await?;
        if a.other_release {
            return Err(JobFailure::new(
                ErrorCode::Conflict,
                "containers of another release than the serving one run; the daemon restarts \
                 nothing",
            ));
        }
        if a.restart.is_empty() {
            let line = if attempts == 0 {
                "nothing needs a restart any more".to_owned()
            } else {
                format!(
                    "{} came up as they should after the restart",
                    join(tried.iter())
                )
            };
            return ctx.log(&line).await;
        }
        if attempts == settings.attempts {
            return Err(gave_up(&project, &env, &tried, attempts, &a, &containers));
        }
        if attempts > 0 {
            ctx.log(&format!(
                "{} still failing; restarting again in {} s",
                join(a.restart.iter()),
                settings.backoff.as_secs()
            ))
            .await?;
            tokio::time::sleep(settings.backoff).await;
        }
        attempts += 1;
        let line = format!(
            "started by the daemon, not an operator: Docker started {} while no daemon was \
             watching this environment (last watched {mark}), before what they depend on was \
             ready, and they are failing; restarting them in dependency order on release \
             {release}, attempt {attempts} of {}",
            started(&a.restart, &containers),
            settings.attempts
        );
        if attempts == 1 {
            ctx.enter(OperationPhase::Deploying, &line).await?;
        } else {
            ctx.log(&line).await?;
        }
        step(
            ctx,
            d,
            &compose,
            Step::Stop,
            &a.restart,
            "stopping before the restart",
        )
        .await?;
        start_in_order(
            ctx,
            d,
            &env,
            &compose,
            &a.restart,
            "starting in dependency order",
        )
        .await?;
        tried.extend(a.restart.iter().cloned());
    }
}

/// [`look`] until nothing bears on the decision is being started, or the
/// settle window ends. Docker not answering fails the operation: nothing
/// is done while it is unreachable.
async fn settled(
    d: &Deployer,
    env: &Environment,
    release: ReleaseId,
    mark: Timestamp,
    settings: Settings,
) -> Result<(Assessment, Vec<ContainerObservation>), JobFailure> {
    let deadline = tokio::time::Instant::now() + settings.settle;
    loop {
        let services = d.store().list_services(env.id).await?;
        let selector = Selector::environment(env.id);
        let read = |e| docker_failure(e, ErrorCode::DeployFailed, "reading the containers");
        let deps = ship_docker::dependencies(d.docker(), &selector)
            .await
            .map_err(read)?;
        let containers = ship_docker::containers(d.docker(), &selector)
            .await
            .map_err(read)?;
        let carried = Carried::read(d.state_dir(), release);
        let a = assess(env, &services, &deps, &containers, &carried, mark);
        if !a.waiting || tokio::time::Instant::now() >= deadline {
            return Ok((a, containers));
        }
        tokio::time::sleep(settings.poll).await;
    }
}

/// The failure once the attempts are spent.
fn gave_up(
    project: &Project,
    env: &Environment,
    tried: &BTreeSet<String>,
    attempts: u32,
    a: &Assessment,
    containers: &[ContainerObservation],
) -> JobFailure {
    let states: Vec<String> = a
        .restart
        .iter()
        .map(|name| {
            let observed = containers
                .iter()
                .find(|c| c.compose_service.as_deref() == Some(name.as_str()))
                .map(|c| &c.observation);
            format!("{name}: {}", describe(observed))
        })
        .collect();
    JobFailure::new(
        ErrorCode::HealthCheckFailed,
        format!(
            "after Docker started the services while no daemon was watching, the daemon \
             restarted {} in dependency order {attempts} times, and they still fail ({}); it \
             does nothing more until it starts again: fix the cause, then run `{}`",
            join(tried.iter()),
            states.join("; "),
            crate::status::restart_command(project, env)
        ),
    )
}

/// The services with when Docker started each of their containers, as the
/// cause event records them (f-064): `app (started at T1, T2)`.
fn started(names: &[String], containers: &[ContainerObservation]) -> String {
    names
        .iter()
        .map(|name| {
            let at: Vec<String> = containers
                .iter()
                .filter(|c| c.compose_service.as_deref() == Some(name.as_str()))
                .filter_map(|c| c.started_at.map(|t| t.to_string()))
                .collect();
            format!("{name} (started at {})", at.join(", "))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn join<'a>(names: impl Iterator<Item = &'a String>) -> String {
    names.map(String::as_str).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ship_core::ContainerState::{Created, Dead, Exited, Restarting, Running};
    use ship_core::HealthCheck::{Failing, Passing, Starting};
    use ship_core::{ProjectId, RecoveryPolicy, ServiceId, ServiceKind, Slug};
    use ship_docker::ShipLabels;

    const MARK: i64 = 1_000_000;

    fn env(desired: DesiredState) -> Environment {
        Environment {
            id: EnvironmentId::from_parts(1, 1).unwrap(),
            project_id: ProjectId::from_parts(1, 1).unwrap(),
            name: Slug::parse("development").unwrap(),
            desired_state: desired,
            recovery_policy: RecoveryPolicy::ObserveOnly,
            created_at: Timestamp::from_unix_millis(0).unwrap(),
        }
    }

    fn service(n: u128, name: &str, desired: DesiredState) -> Service {
        Service {
            id: ServiceId::from_parts(1, n).unwrap(),
            environment_id: EnvironmentId::from_parts(1, 1).unwrap(),
            name: name.to_owned(),
            kind: ServiceKind::Compose,
            port: None,
            desired_state: desired,
            created_at: Timestamp::from_unix_millis(0).unwrap(),
        }
    }

    fn release(n: u128) -> ReleaseId {
        ReleaseId::from_parts(1, n).unwrap()
    }

    fn container(
        name: &str,
        state: ContainerState,
        health: HealthCheck,
        started: i64,
    ) -> ContainerObservation {
        ContainerObservation {
            id: "a".repeat(64),
            name: format!("c-{name}"),
            compose_service: Some(name.to_owned()),
            labels: ShipLabels {
                project: ProjectId::from_parts(1, 1).unwrap(),
                environment: EnvironmentId::from_parts(1, 1).unwrap(),
                service: Some(ServiceId::from_parts(1, 9).unwrap()),
                release: release(1),
            },
            observation: Observation::Reachable {
                container: state,
                health,
                oom_killed: false,
            },
            restart_count: 0,
            started_at: Some(Timestamp::from_unix_millis(started).unwrap()),
        }
    }

    fn deps(condition: &str) -> BTreeMap<String, Vec<Dependency>> {
        BTreeMap::from([
            (
                "app".to_owned(),
                vec![Dependency {
                    service: "db".to_owned(),
                    condition: condition.to_owned(),
                }],
            ),
            ("db".to_owned(), vec![]),
        ])
    }

    fn services() -> Vec<Service> {
        vec![
            service(1, "db", DesiredState::Running),
            service(2, "app", DesiredState::Running),
        ]
    }

    fn run(
        e: &Environment,
        s: &[Service],
        app: ContainerObservation,
        db: ContainerObservation,
    ) -> Assessment {
        assess(
            e,
            s,
            &deps("service_healthy"),
            &[db, app],
            &Carried::new(release(1)),
            Timestamp::from_unix_millis(MARK).unwrap(),
        )
    }

    fn late(name: &str, state: ContainerState, health: HealthCheck) -> ContainerObservation {
        container(name, state, health, MARK + 1)
    }

    #[test]
    fn a_dependent_started_too_early_and_failing_is_restarted() {
        let e = env(DesiredState::Running);
        let healthy_db = late("db", Running, Passing);
        for failing in [
            late("app", Running, Failing),
            late("app", Exited { exit_code: 1 }, HealthCheck::None),
            late("app", Dead, HealthCheck::None),
        ] {
            let a = run(&e, &services(), failing.clone(), healthy_db.clone());
            assert_eq!(a.restart, ["app"], "{failing:?}");
            assert!(!a.waiting && a.blocked.is_empty());
        }
    }

    #[test]
    fn nothing_for_what_is_fine_or_was_watched() {
        let e = env(DesiredState::Running);
        let db = late("db", Running, Passing);
        for fine in [
            late("app", Running, Passing),
            late("app", Running, HealthCheck::None),
            late("app", Exited { exit_code: 0 }, HealthCheck::None),
        ] {
            let a = run(&e, &services(), fine.clone(), db.clone());
            assert_eq!(a, Assessment::default(), "{fine:?}");
        }
        // Started before the mark: an ordinary daemon restart.
        let early = container("app", Running, Failing, MARK);
        assert_eq!(
            run(&e, &services(), early, db.clone()),
            Assessment::default()
        );
        // No start time at all.
        let mut unknown = late("app", Running, Failing);
        unknown.started_at = None;
        assert_eq!(run(&e, &services(), unknown, db), Assessment::default());
    }

    #[test]
    fn what_docker_is_still_starting_is_waited_for() {
        let e = env(DesiredState::Running);
        let db = late("db", Running, Passing);
        for pending in [
            late("app", Running, Starting),
            late("app", Created, HealthCheck::None),
            late("app", Restarting, HealthCheck::None),
        ] {
            let a = run(&e, &services(), pending.clone(), db.clone());
            assert!(a.waiting && a.restart.is_empty(), "{pending:?}");
        }
        let a = run(
            &e,
            &services(),
            late("app", Running, Failing),
            late("db", Running, Starting),
        );
        assert!(a.waiting && a.restart.is_empty(), "{a:?}");
    }

    #[test]
    fn a_dependency_not_ready_or_not_wanted_blocks_the_restart() {
        let e = env(DesiredState::Running);
        let app = late("app", Running, Failing);
        let a = run(&e, &services(), app.clone(), late("db", Running, Failing));
        assert!(a.restart.is_empty());
        assert_eq!(a.blocked.len(), 1);
        assert!(
            a.blocked[0].starts_with("app: db does not meet service_healthy"),
            "{a:?}"
        );
        let stopped_db = vec![
            service(1, "db", DesiredState::Stopped),
            service(2, "app", DesiredState::Running),
        ];
        let a = run(&e, &stopped_db, app, late("db", Running, Passing));
        assert!(a.restart.is_empty());
        assert_eq!(a.blocked, ["app: db is not desired running"]);
    }

    #[test]
    fn stopped_environments_services_and_other_releases_are_left_alone() {
        let app = late("app", Running, Failing);
        let db = late("db", Running, Passing);
        let stopped = env(DesiredState::Stopped);
        assert_eq!(
            run(&stopped, &services(), app.clone(), db.clone()),
            Assessment::default()
        );
        let stopped_app = vec![
            service(1, "db", DesiredState::Running),
            service(2, "app", DesiredState::Stopped),
        ];
        let e = env(DesiredState::Running);
        assert_eq!(
            run(&e, &stopped_app, app.clone(), db.clone()),
            Assessment::default()
        );
        let mut other = db;
        other.labels.release = release(2);
        let a = run(&e, &services(), app, other);
        assert!(a.other_release && a.restart.is_empty());
    }

    fn replicas(app: &[ContainerObservation]) -> Assessment {
        let mut containers = vec![late("db", Running, Passing)];
        containers.extend_from_slice(app);
        assess(
            &env(DesiredState::Running),
            &services(),
            &deps("service_healthy"),
            &containers,
            &Carried::new(release(1)),
            Timestamp::from_unix_millis(MARK).unwrap(),
        )
    }

    #[test]
    fn late_and_failing_must_hold_of_the_same_replica() {
        // An old failing replica beside a new healthy one: no container is
        // both late and failing.
        let a = replicas(&[
            container("app", Running, Failing, MARK),
            late("app", Running, Passing),
        ]);
        assert!(a.restart.is_empty() && !a.waiting, "{a:?}");
        // Every replica late and failing: restarted.
        let a = replicas(&[
            late("app", Running, Failing),
            late("app", Exited { exit_code: 1 }, HealthCheck::None),
        ]);
        assert_eq!(a.restart, ["app"], "{a:?}");
    }

    #[test]
    fn a_restart_that_would_touch_an_ineligible_replica_is_not_done() {
        // A late failing replica beside a healthy one, or one started
        // before the mark: the service-wide stop would touch it.
        for other in [
            late("app", Running, Passing),
            container("app", Running, Failing, MARK),
        ] {
            let a = replicas(&[late("app", Running, Failing), other.clone()]);
            assert!(a.restart.is_empty() && !a.waiting, "{other:?} {a:?}");
            assert_eq!(a.blocked.len(), 1, "{a:?}");
            assert!(a.blocked[0].starts_with("app: not every replica"), "{a:?}");
        }
        // Beside a replica Docker is restarting: left to Docker, waited for.
        for pending in [
            late("app", Restarting, HealthCheck::None),
            container("app", Restarting, HealthCheck::None, MARK),
        ] {
            let a = replicas(&[late("app", Running, Failing), pending.clone()]);
            assert!(a.restart.is_empty() && a.waiting, "{pending:?} {a:?}");
        }
    }

    #[test]
    fn a_service_without_dependencies_is_left_to_docker() {
        let e = env(DesiredState::Running);
        let a = assess(
            &e,
            &services(),
            &BTreeMap::from([("app".to_owned(), vec![]), ("db".to_owned(), vec![])]),
            &[late("db", Running, Passing), late("app", Running, Failing)],
            &Carried::new(release(1)),
            Timestamp::from_unix_millis(MARK).unwrap(),
        );
        assert_eq!(a, Assessment::default());
    }

    #[test]
    fn a_kept_service_carries_an_earlier_release_of_the_serving_one() {
        // Release 2 serves; db's containers were kept from release 1.
        let e = env(DesiredState::Running);
        let mut app = late("app", Running, Failing);
        app.labels.release = release(2);
        let db = late("db", Running, Passing);
        let carried = Carried::with_kept(release(2), [("db".to_owned(), release(1))].into());
        let a = assess(
            &e,
            &services(),
            &deps("service_healthy"),
            &[db.clone(), app.clone()],
            &carried,
            Timestamp::from_unix_millis(MARK).unwrap(),
        );
        assert!(!a.other_release, "{a:?}");
        assert_eq!(a.restart, ["app"], "{a:?}");
        // Without the record, db's release is another one.
        let a = assess(
            &e,
            &services(),
            &deps("service_healthy"),
            &[db, app],
            &Carried::new(release(2)),
            Timestamp::from_unix_millis(MARK).unwrap(),
        );
        assert!(a.other_release, "{a:?}");
    }
}
