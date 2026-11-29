//! `ship restart PROJECT` against the real Docker Engine (fix-0015): an
//! app that depends on a database with `condition: service_healthy` is
//! started only once the database is healthy, and a database that never
//! becomes healthy fails the restart, and a start after a stop, naming it.
//! Ignored by `make verify`;
//! CI's `docker` job runs it with `--ignored`.
//!
//! `db` drops its readiness file when it is stopped and writes it 3 s after
//! it starts, unless `/shared/broken` exists; its health check is that
//! file. `app` appends `ok` to `/shared/app` when it starts with the file
//! present, `early` when it starts before.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use ship_core::{EnvironmentId, OperationId, OperationPhase, RevisionId, Slug};
use ship_daemon::DeploySettings;
use ship_docker::{ComposeProject, Runner, compose};
use ship_net::client::{self, RequestBody};
use ship_net::{StaticTailnet, Target};
use ship_source::{Options, pack, scan};
use ship_store::{Operation, Store};

const TIMEOUT: Duration = Duration::from_secs(300);

const COMPOSE: &str = r#"services:
  db:
    image: busybox:1.36
    command:
      - sh
      - -c
      - >-
        trap 'rm -f /shared/ready; exit 0' TERM;
        rm -f /shared/ready;
        if [ ! -f /shared/broken ]; then (sleep 3; touch /shared/ready) & fi;
        while true; do sleep 1; done
    volumes:
      - shared:/shared
    healthcheck:
      test: ["CMD", "test", "-f", "/shared/ready"]
      interval: 1s
      retries: 3
      start_period: 10s
  app:
    image: busybox:1.36
    command:
      - sh
      - -c
      - >-
        trap 'exit 0' TERM;
        if [ -f /shared/ready ]; then echo ok >> /shared/app; else echo early >> /shared/app; fi;
        while true; do sleep 1; done
    volumes:
      - shared:/shared
    depends_on:
      db:
        condition: service_healthy
volumes:
  shared: {}
"#;

struct Daemon {
    _dir: tempfile::TempDir,
    target: Target,
    running: ship_daemon::Running,
}

impl Daemon {
    fn store(&self) -> &Store {
        self.running.store()
    }

    async fn post(&self, path: &str, key: &str, body: Option<Value>) -> Operation {
        let headers = [
            ("content-type", "application/json"),
            ("idempotency-key", key),
        ];
        let body = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
        let r = client::post(
            &self.target,
            path,
            &headers,
            RequestBody::bytes(body),
            TIMEOUT,
        )
        .await
        .unwrap();
        let json: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(r.status, 202, "{json}");
        let id: OperationId = json["id"].as_str().unwrap().parse().unwrap();
        finished(self.store(), id).await
    }
}

async fn daemon() -> Daemon {
    let dir = tempfile::tempdir().unwrap();
    let mut config = common::config(dir.path());
    config.docker = Runner::docker();
    config.deploy = DeploySettings {
        settle: Duration::from_secs(2),
        verify_timeout: Duration::from_secs(90),
        step_timeout: Duration::from_secs(300),
        poll: Duration::from_millis(500),
    };
    config.tailnet = Arc::new(StaticTailnet(None));
    let running = ship_daemon::start(&config).await.unwrap();
    let target = Target::Local {
        socket: running.socket_path().to_path_buf(),
    };
    Daemon {
        _dir: dir,
        target,
        running,
    }
}

async fn finished(store: &Store, id: OperationId) -> Operation {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let op = store.get_operation(id).await.unwrap();
        if op.phase.is_terminal() {
            return op;
        }
        assert!(tokio::time::Instant::now() < deadline, "{op:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn upload(d: &Daemon, files: &[(&str, &str)]) -> RevisionId {
    let root = tempfile::tempdir().unwrap();
    for (name, content) in files {
        std::fs::write(root.path().join(name), content).unwrap();
    }
    let options = Options {
        home: Some(PathBuf::from("/nonexistent/ship-test-home")),
        ..Options::default()
    };
    let selection = scan(root.path(), &options).unwrap();
    let mut stream = Vec::new();
    let packed = pack(&selection, &mut stream).unwrap();
    let key = format!("upload-{}", packed.sha256);
    let headers = [
        ("idempotency-key", key.as_str()),
        ("ship-snapshot-sha256", packed.sha256.as_str()),
    ];
    let r = client::post(
        &d.target,
        "/api/v1/projects/app/uploads",
        &headers,
        RequestBody::bytes(stream),
        TIMEOUT,
    )
    .await
    .unwrap();
    let json: Value = serde_json::from_slice(&r.body).unwrap();
    assert!(r.status == 201 || r.status == 200, "{json}");
    json["revision_id"].as_str().unwrap().parse().unwrap()
}

async fn environment(d: &Daemon) -> EnvironmentId {
    d.store()
        .get_or_create_project(&Slug::parse("app").unwrap())
        .await
        .unwrap()
        .environment
        .id
}

/// `docker` with `args`: its stdout, trimmed.
fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real Docker Engine; run by the CI docker job"]
async fn restart_starts_a_dependent_only_once_its_dependency_is_healthy() {
    let d = daemon().await;
    let rev = upload(&d, &[("compose.yaml", COMPOSE)]).await;
    let body = json!({ "revision_id": rev.to_string(), "confirm": true });
    let op = d
        .post("/api/v1/projects/app/deployments", "deploy", Some(body))
        .await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    let project = ComposeProject::new(environment(&d).await);
    let db = format!("{}-db-1", project.name());
    let app = format!("{}-app-1", project.name());
    assert_eq!(docker(&["exec", &app, "cat", "/shared/app"]), "ok");

    // Restarted together, app comes up only after db is healthy again.
    let op = d
        .post("/api/v1/projects/app/restart", "restart", None)
        .await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    assert_eq!(docker(&["exec", &app, "cat", "/shared/app"]), "ok\nok");

    // A db that never becomes healthy fails the restart naming it, and
    // app is left stopped.
    docker(&["exec", &db, "touch", "/shared/broken"]);
    let op = d.post("/api/v1/projects/app/restart", "broken", None).await;
    assert_eq!(op.phase, OperationPhase::Failed, "{op:?}");
    assert_eq!(op.failure_code.as_deref(), Some("health_check_failed"));
    let message = op.failure_message.as_deref().unwrap();
    assert!(
        message.starts_with("db did not meet service_healthy"),
        "{message}"
    );
    assert!(message.contains("so app did not start"), "{message}");
    assert_eq!(
        docker(&["inspect", "--format", "{{.State.Running}}", &app]),
        "false"
    );

    // Stopped and started again, the same never-healthy db fails the
    // start naming it, and app is left stopped.
    let op = d.post("/api/v1/projects/app/stop", "stop", None).await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    let op = d.post("/api/v1/projects/app/start", "start", None).await;
    assert_eq!(op.phase, OperationPhase::Failed, "{op:?}");
    assert_eq!(op.failure_code.as_deref(), Some("health_check_failed"));
    let message = op.failure_message.as_deref().unwrap();
    assert!(
        message.starts_with("db did not meet service_healthy"),
        "{message}"
    );
    assert!(message.contains("so app did not start"), "{message}");
    assert_eq!(
        docker(&["inspect", "--format", "{{.State.Running}}", &app]),
        "false"
    );

    docker(&["exec", &db, "rm", "-f", "/shared/broken"]);
    let _ = compose::down(
        &Runner::docker(),
        &project,
        TIMEOUT,
        &mut |_: ship_docker::Line| {},
    )
    .await;
}
