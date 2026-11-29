//! What a daemon start does about a service Docker started too early while
//! no daemon was watching (feat-0004), against a fake `docker` that records
//! every invocation in `$FAKE_DIR/log`.
//!
//! The fake lists `$FAKE_DIR/ids` for `ps`; `container inspect` prints
//! `<name>.json` for each name in `$FAKE_DIR/services`; `compose start --
//! <names>` replaces `<name>.json` with `<name>.started.json` where there is
//! one; while `$FAKE_DIR/unreachable` exists every command fails as an
//! unreachable Docker does.
//!
//! `my-app` has `db` and `app`, `app` depending on `db` with
//! `service_healthy`, one deployment that succeeded, and is seeded with the
//! first daemon running; the containers are then written as Docker left
//! them, and the daemon is started again on the same state directory.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use ship_core::api::RECOVER_KIND;
use ship_core::{
    DeploymentResult, DesiredState, ErrorCode, OperationPhase, ReleaseId, RevisionKind,
    ServiceKind, Slug, Timestamp,
};
use ship_daemon::boot::Settings;
use ship_daemon::{Config, DeploySettings};
use ship_docker::Runner;
use ship_net::Target;
use ship_net::client;
use ship_store::{
    Environment, NewDeployment, NewOperation, NewRelease, NewRevision, NewService, Operation,
    OperationFailure, Project, Service, SettingScope, Store,
};

const TIMEOUT: Duration = Duration::from_secs(30);

const FAKE: &str = r##"#!/bin/sh
d="$FAKE_DIR"
line=""
for a in "$@"; do line="$line[$a]"; done
printf '%s\n' "$line" >> "$d/log"
if [ -f "$d/unreachable" ]; then
  echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?" >&2
  exit 1
fi
inspect() {
  printf '['
  sep=''
  for s in $(cat "$d/services"); do
    printf '%s' "$sep"
    cat "$d/$s.json"
    sep=','
  done
  printf ']\n'
}
case "$1" in
  ps) cat "$d/ids" 2>/dev/null; exit 0;;
  network) exit 0;;
  container)
    if [ "$2" = inspect ]; then inspect; exit 0; fi
    exit 64;;
  compose) ;;
  *) exit 64;;
esac
cmd=""
after=""
named=""
for a in "$@"; do
  if [ -n "$after" ]; then named="$named $a"; continue; fi
  if [ "$a" = "--" ]; then after=1; continue; fi
  if [ -z "$cmd" ]; then
    case "$a" in stop|start|restart|down|up) cmd="$a";; esac
  fi
done
if [ "$cmd" = start ]; then
  for s in $named; do
    if [ -f "$d/$s.started.json" ]; then cp "$d/$s.started.json" "$d/$s.json"; fi
  done
fi
exit 0
"##;

const DB_ID: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const APP_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn script() -> &'static Path {
    static PATH: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &PATH
        .get_or_init(|| {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("docker");
            fs::write(&path, FAKE).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            (dir, path)
        })
        .1
}

struct Fixture {
    _dir: tempfile::TempDir,
    config: Config,
    fake: PathBuf,
    running: Option<ship_daemon::Running>,
    project: Project,
    env: Environment,
    rel: ReleaseId,
}

impl Fixture {
    fn store(&self) -> &Store {
        self.running.as_ref().unwrap().store()
    }

    fn control(&self, name: &str, content: &str) {
        fs::write(self.fake.join(name), content).unwrap();
    }

    fn invocations(&self) -> Vec<String> {
        fs::read_to_string(self.fake.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The fake's invocations that change containers.
    fn mutations(&self) -> Vec<String> {
        self.invocations()
            .into_iter()
            .filter(|l| {
                ["[up]", "[start]", "[stop]", "[restart]", "[down]"]
                    .iter()
                    .any(|c| l.contains(c))
            })
            .collect()
    }

    /// The daemon stopped and started again on the same state directory,
    /// with the fake's log emptied; returns once the start's check ended.
    async fn restart_daemon(&mut self) {
        self.running.take().unwrap().shutdown().await.unwrap();
        let _ = fs::remove_file(self.fake.join("log"));
        let running = ship_daemon::start(&self.config).await.unwrap();
        tokio::time::timeout(TIMEOUT, running.boot_checked())
            .await
            .expect("the check after the start ends");
        self.running = Some(running);
    }

    async fn recover_operations(&self) -> Vec<Operation> {
        self.store()
            .list_operations(self.env.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|o| o.kind == RECOVER_KIND)
            .collect()
    }

    async fn status(&self) -> Value {
        let target = Target::Local {
            socket: self.running.as_ref().unwrap().socket_path().to_path_buf(),
        };
        let r = client::get(&target, "/api/v1/projects/my-app/status", TIMEOUT)
            .await
            .unwrap();
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        serde_json::from_slice(&r.body).unwrap()
    }

    /// Writes a container as Docker reports it: `service`'s, or one without
    /// Ship's labels when `service` is `None`.
    fn container(
        &self,
        file: &str,
        id: &str,
        name: &str,
        service: Option<&Service>,
        state: Value,
        depends_on: Option<&str>,
    ) {
        let mut labels = json!({
            "com.docker.compose.project": self.env.compose_project(),
            "com.docker.compose.service": name,
        });
        if let Some(s) = service {
            labels["dev.ship.project"] = json!(self.project.id.to_string());
            labels["dev.ship.environment"] = json!(self.env.id.to_string());
            labels["dev.ship.service"] = json!(s.id.to_string());
            labels["dev.ship.release"] = json!(self.rel.to_string());
        }
        if let Some(d) = depends_on {
            labels["com.docker.compose.depends_on"] = json!(d);
        }
        let doc = json!({
            "Id": id,
            "Name": format!("/{}-{name}-1", self.env.compose_project()),
            "RestartCount": 0,
            "State": state,
            "Config": { "Labels": labels },
        });
        self.control(&format!("{file}.json"), &doc.to_string());
    }
}

fn now() -> Timestamp {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    Timestamp::from_unix_millis(i64::try_from(ms).unwrap()).unwrap()
}

fn state(status: &str, health: Option<&str>, started: Timestamp) -> Value {
    let mut s = json!({
        "Status": status,
        "ExitCode": 0,
        "OOMKilled": false,
        "StartedAt": started.to_string(),
    });
    if let Some(h) = health {
        s["Health"] = json!({ "Status": h });
    }
    s
}

/// The daemon started on a fake with nothing, `my-app` seeded with `db`
/// and `app` and one succeeded deployment.
async fn fixture(settings: Settings) -> (Fixture, Service, Service) {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("fake");
    fs::create_dir(&fake).unwrap();
    let mut config = common::config(dir.path());
    config.docker = Runner::new(script()).env("FAKE_DIR", &fake);
    config.deploy = DeploySettings {
        settle: Duration::from_millis(200),
        verify_timeout: Duration::from_secs(5),
        step_timeout: Duration::from_secs(30),
        poll: Duration::from_millis(50),
    };
    config.recover = settings;
    let running = ship_daemon::start(&config).await.unwrap();
    let store = running.store();
    let ensured = store
        .get_or_create_project(&Slug::parse("my-app").unwrap())
        .await
        .unwrap();
    let env = ensured.environment;
    let service = |name: &str| NewService {
        name: name.to_owned(),
        kind: ServiceKind::Compose,
        port: None,
    };
    let db = store.create_service(env.id, &service("db")).await.unwrap();
    let app = store.create_service(env.id, &service("app")).await.unwrap();
    let rev = store
        .create_revision(
            ensured.project.id,
            &NewRevision {
                kind: RevisionKind::Snapshot,
                source_ref: "sha256:aa",
                manifest_fingerprint: None,
            },
        )
        .await
        .unwrap()
        .id;
    let rel = store
        .create_release(
            rev,
            &NewRelease {
                images: &["sha256:img".to_owned()],
                config_fingerprint: "cfg",
            },
        )
        .await
        .unwrap()
        .id;
    let op = store
        .create_operation(&NewOperation {
            idempotency_key: "seed",
            kind: "push",
            environment_id: Some(env.id),
        })
        .await
        .unwrap()
        .operation
        .id;
    let dep = store
        .create_deployment(&NewDeployment {
            environment_id: env.id,
            revision_id: rev,
            operation_id: op,
            previous_release_id: None,
        })
        .await
        .unwrap();
    store.set_deployment_release(dep.id, rel).await.unwrap();
    store
        .finish_deployment(dep.id, DeploymentResult::Succeeded)
        .await
        .unwrap();
    store
        .advance_operation(op, OperationPhase::Succeeded)
        .await
        .unwrap();
    let f = Fixture {
        _dir: dir,
        config,
        fake,
        running: Some(running),
        project: ensured.project,
        env,
        rel,
    };
    f.control("ids", &format!("{DB_ID}\n{APP_ID}\n"));
    f.control("services", "db app");
    (f, db, app)
}

fn quick() -> Settings {
    Settings {
        settle: Duration::from_secs(1),
        poll: Duration::from_millis(50),
        attempts: 2,
        backoff: Duration::from_millis(10),
    }
}

/// After the seed: `db` healthy, `app` as `app_health`, both started now,
/// after every mark the seed left.
async fn docker_started_both(f: &Fixture, db: &Service, app: &Service, app_health: &str) {
    tokio::time::sleep(Duration::from_millis(20)).await;
    let at = now();
    f.container(
        "db",
        DB_ID,
        "db",
        Some(db),
        state("running", Some("healthy"), at),
        Some(""),
    );
    f.container(
        "app",
        APP_ID,
        "app",
        Some(app),
        state("running", Some(app_health), at),
        Some("db:service_healthy:false"),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dependent_docker_started_too_early_is_restarted_alone_in_order() {
    let (mut f, db, app) = fixture(quick()).await;
    docker_started_both(&f, &db, &app, "unhealthy").await;
    let as_left: Value =
        serde_json::from_str(&fs::read_to_string(f.fake.join("app.json")).unwrap()).unwrap();
    let app_started = as_left["State"]["StartedAt"].as_str().unwrap().to_owned();
    // Once started again, after db: healthy.
    let healthy = json!({
        "Id": APP_ID,
        "Name": format!("/{}-app-1", f.env.compose_project()),
        "RestartCount": 0,
        "State": state("running", Some("healthy"), now()),
        "Config": { "Labels": {
            "com.docker.compose.project": f.env.compose_project(),
            "com.docker.compose.service": "app",
            "com.docker.compose.depends_on": "db:service_healthy:false",
            "dev.ship.project": f.project.id.to_string(),
            "dev.ship.environment": f.env.id.to_string(),
            "dev.ship.service": app.id.to_string(),
            "dev.ship.release": f.rel.to_string(),
        }},
    });
    f.control("app.started.json", &healthy.to_string());

    f.restart_daemon().await;

    let ops = f.recover_operations().await;
    assert_eq!(ops.len(), 1, "{ops:?}");
    assert_eq!(ops[0].phase, OperationPhase::Succeeded, "{:?}", ops[0]);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 2, "{mutations:?}");
    assert!(mutations[0].ends_with("[stop][--][app]"), "{mutations:?}");
    assert!(mutations[1].ends_with("[start][--][app]"), "{mutations:?}");
    // Said to be the daemon's, in its events and its audit event; the
    // cause names when Docker started the container (f-064).
    let events = f.store().events_after(ops[0].id, 0).await.unwrap();
    let cause = events
        .iter()
        .find(|e| {
            e.message
                .starts_with("started by the daemon, not an operator")
        })
        .unwrap_or_else(|| panic!("{events:?}"));
    assert!(
        cause
            .message
            .contains(&format!("Docker started app (started at {app_started})")),
        "{}",
        cause.message
    );
    let audit = f.store().list_audit_events().await.unwrap();
    let ours: Vec<_> = audit.iter().filter(|a| a.action == RECOVER_KIND).collect();
    assert_eq!(ours.len(), 1, "{audit:?}");
    assert_eq!(ours[0].actor, "daemon");
    assert_eq!(ours[0].target, f.env.id.to_string());
    // Nothing to report once it worked; desired state unchanged.
    assert_eq!(f.status().await["recovery"], Value::Null);
    let env = f.store().get_environment(f.env.id).await.unwrap();
    assert_eq!(env.desired_state, DesiredState::Running);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operation_left_unfinished_does_not_move_the_watched_mark() {
    let (mut f, db, app) = fixture(quick()).await;
    // A non-deployment operation the previous daemon left in flight: the
    // next start interrupts it, which must not count as watching (f-063).
    let op = f
        .store()
        .create_operation(&NewOperation {
            idempotency_key: "left",
            kind: "restart",
            environment_id: Some(f.env.id),
        })
        .await
        .unwrap()
        .operation
        .id;
    f.store()
        .advance_operation(op, OperationPhase::Deploying)
        .await
        .unwrap();
    docker_started_both(&f, &db, &app, "unhealthy").await;
    let healthy = json!({
        "Id": APP_ID,
        "Name": format!("/{}-app-1", f.env.compose_project()),
        "RestartCount": 0,
        "State": state("running", Some("healthy"), now()),
        "Config": { "Labels": {
            "com.docker.compose.project": f.env.compose_project(),
            "com.docker.compose.service": "app",
            "com.docker.compose.depends_on": "db:service_healthy:false",
            "dev.ship.project": f.project.id.to_string(),
            "dev.ship.environment": f.env.id.to_string(),
            "dev.ship.service": app.id.to_string(),
            "dev.ship.release": f.rel.to_string(),
        }},
    });
    f.control("app.started.json", &healthy.to_string());

    f.restart_daemon().await;

    let left = f.store().get_operation(op).await.unwrap();
    assert_eq!(left.phase, OperationPhase::Interrupted, "{left:?}");
    let ops = f.recover_operations().await;
    assert_eq!(ops.len(), 1, "{ops:?}");
    assert_eq!(ops[0].phase, OperationPhase::Succeeded, "{:?}", ops[0]);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 2, "{mutations:?}");
    assert!(mutations[0].ends_with("[stop][--][app]"), "{mutations:?}");
    assert!(mutations[1].ends_with("[start][--][app]"), "{mutations:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dependent_that_stays_failing_is_tried_a_bounded_number_of_times() {
    let (mut f, db, app) = fixture(quick()).await;
    docker_started_both(&f, &db, &app, "unhealthy").await;

    f.restart_daemon().await;

    let ops = f.recover_operations().await;
    assert_eq!(ops.len(), 1, "{ops:?}");
    let op = &ops[0];
    assert_eq!(op.phase, OperationPhase::Failed, "{op:?}");
    assert_eq!(
        op.failure_code.as_deref(),
        Some(ErrorCode::HealthCheckFailed.as_str())
    );
    let message = op.failure_message.as_deref().unwrap();
    assert!(
        message.contains("restarted app in dependency order 2 times"),
        "{message}"
    );
    assert!(message.contains("app: it is unhealthy"), "{message}");
    assert!(message.ends_with("run `ship restart my-app`"), "{message}");
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 4, "{mutations:?}");
    // `ship status` says what it tried and what to run.
    let status = f.status().await;
    assert_eq!(status["recovery"]["operation_id"], op.id.to_string());
    assert_eq!(status["recovery"]["message"], message);
    assert_eq!(status["recovery"]["command"], "ship restart my-app");
    // Another start: the containers started before the mark it now reads,
    // so nothing more is tried.
    f.restart_daemon().await;
    assert_eq!(f.recover_operations().await.len(), 1);
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

/// The daemon restarted after `prepare`; nothing may be done.
async fn nothing_done(f: &mut Fixture) {
    f.restart_daemon().await;
    let ops = f.recover_operations().await;
    assert!(ops.is_empty(), "{ops:?}");
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_for_a_healthy_project() {
    let (mut f, db, app) = fixture(quick()).await;
    docker_started_both(&f, &db, &app, "healthy").await;
    nothing_done(&mut f).await;
    assert_eq!(f.status().await["recovery"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_after_an_ordinary_daemon_restart() {
    let (mut f, db, app) = fixture(quick()).await;
    // Started long before the daemon last looked.
    let before = Timestamp::from_unix_millis(1_600_000_000_000).unwrap();
    f.container(
        "db",
        DB_ID,
        "db",
        Some(&db),
        state("running", Some("healthy"), before),
        Some(""),
    );
    f.container(
        "app",
        APP_ID,
        "app",
        Some(&app),
        state("running", Some("unhealthy"), before),
        Some("db:service_healthy:false"),
    );
    nothing_done(&mut f).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_when_turned_off_for_the_host_or_the_project() {
    let (mut f, db, app) = fixture(quick()).await;
    docker_started_both(&f, &db, &app, "unhealthy").await;
    f.store()
        .set_setting(SettingScope::Host, "recovery.restart", "off", "operator")
        .await
        .unwrap();
    nothing_done(&mut f).await;

    // The project's own value wins over the host's `on`.
    let (mut f, db, app) = fixture(quick()).await;
    f.store()
        .set_setting(SettingScope::Host, "recovery.restart", "on", "operator")
        .await
        .unwrap();
    f.store()
        .set_setting(
            SettingScope::Project(f.project.id),
            "recovery.restart",
            "off",
            "operator",
        )
        .await
        .unwrap();
    docker_started_both(&f, &db, &app, "unhealthy").await;
    nothing_done(&mut f).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_for_a_stopped_environment_or_service() {
    let (mut f, db, app) = fixture(quick()).await;
    f.store()
        .set_desired_state(f.env.id, DesiredState::Stopped)
        .await
        .unwrap();
    docker_started_both(&f, &db, &app, "unhealthy").await;
    nothing_done(&mut f).await;

    let (mut f, db, app) = fixture(quick()).await;
    f.store()
        .set_service_desired_state(db.id, DesiredState::Stopped)
        .await
        .unwrap();
    docker_started_both(&f, &db, &app, "unhealthy").await;
    nothing_done(&mut f).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_while_a_deployment_is_interrupted() {
    let (mut f, db, app) = fixture(quick()).await;
    let store = f.store();
    let deployments = store.list_deployments(f.env.id).await.unwrap();
    let op = store
        .create_operation(&NewOperation {
            idempotency_key: "cut",
            kind: "push",
            environment_id: Some(f.env.id),
        })
        .await
        .unwrap()
        .operation
        .id;
    let cut = store
        .create_deployment(&NewDeployment {
            environment_id: f.env.id,
            revision_id: deployments[0].revision_id,
            operation_id: op,
            previous_release_id: Some(f.rel),
        })
        .await
        .unwrap();
    store
        .finish_deployment(cut.id, DeploymentResult::Interrupted)
        .await
        .unwrap();
    store
        .advance_operation(op, OperationPhase::Deploying)
        .await
        .unwrap();
    store
        .fail_operation(
            op,
            OperationPhase::Interrupted,
            &OperationFailure {
                code: ErrorCode::Interrupted,
                message: "cut",
            },
        )
        .await
        .unwrap();
    docker_started_both(&f, &db, &app, "unhealthy").await;
    nothing_done(&mut f).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_while_docker_does_not_answer() {
    let (mut f, db, app) = fixture(quick()).await;
    docker_started_both(&f, &db, &app, "unhealthy").await;
    f.control("unreachable", "");
    nothing_done(&mut f).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_when_the_dependency_is_not_ready() {
    let (mut f, db, app) = fixture(quick()).await;
    docker_started_both(&f, &db, &app, "unhealthy").await;
    f.container(
        "db",
        DB_ID,
        "db",
        Some(&db),
        state("running", Some("unhealthy"), now()),
        Some(""),
    );
    nothing_done(&mut f).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_done_to_containers_of_another_release() {
    let (mut f, db, app) = fixture(quick()).await;
    docker_started_both(&f, &db, &app, "unhealthy").await;
    let other = f
        .store()
        .create_release(
            f.store().list_deployments(f.env.id).await.unwrap()[0].revision_id,
            &NewRelease {
                images: &["sha256:other".to_owned()],
                config_fingerprint: "cfg2",
            },
        )
        .await
        .unwrap()
        .id;
    let serving = f.rel;
    f.rel = other;
    f.container(
        "db",
        DB_ID,
        "db",
        Some(&db),
        state("running", Some("healthy"), now()),
        Some(""),
    );
    f.rel = serving;
    nothing_done(&mut f).await;
}
