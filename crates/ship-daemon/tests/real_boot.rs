//! The daemon's restart of what Docker started too early (feat-0004),
//! against the real Docker Engine. Ignored by `make verify`; CI's `docker`
//! job runs it with `--ignored`. `real_reboot.rs` does the same through a
//! restart of the Engine itself.
//!
//! `db` serves `http://db:8080/` 3 s after it starts and is healthy once it
//! answers. `app` asks `db` once when it starts: when `db` answers it
//! appends `ok` to `/shared/app` and is healthy from then on; when not, it
//! appends `early` and is unhealthy for as long as it runs. Docker starting
//! both at once, as at a boot, leaves `app` unhealthy.
//!
//! With the daemon down, `docker start` of `db` and `app` together does
//! what a boot does; the next daemon start restarts `app` alone, in
//! dependency order, and it comes up healthy. A container Ship did not
//! create, failing as well, is left as it is. A project Docker brought up
//! healthy gets nothing.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use ship_core::api::RECOVER_KIND;
use ship_core::{EnvironmentId, OperationId, OperationPhase, Slug};
use ship_daemon::boot::Settings;
use ship_daemon::{Config, DeploySettings};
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
        mkdir -p /www && echo ok > /www/index.html && sleep 3 &&
        exec httpd -f -p 8080 -h /www
    healthcheck:
      test: ["CMD", "wget", "-q", "-O", "/dev/null", "http://127.0.0.1:8080/"]
      interval: 1s
      retries: 3
      start_period: 10s
    restart: unless-stopped
  app:
    image: busybox:1.36
    command:
      - sh
      - -c
      - >-
        trap 'exit 0' TERM;
        rm -f /tmp/ok;
        if wget -q -T 2 -O /dev/null http://db:8080/; then touch /tmp/ok; echo ok >> /shared/app;
        else echo early >> /shared/app; fi;
        while true; do sleep 1; done
    volumes:
      - shared:/shared
    healthcheck:
      test: ["CMD", "test", "-f", "/tmp/ok"]
      interval: 1s
      retries: 2
      start_period: 2s
    depends_on:
      db:
        condition: service_healthy
    restart: unless-stopped
volumes:
  shared: {}
"#;

struct Daemon {
    _dir: tempfile::TempDir,
    config: Config,
    running: Option<ship_daemon::Running>,
}

impl Daemon {
    fn running(&self) -> &ship_daemon::Running {
        self.running.as_ref().unwrap()
    }

    fn store(&self) -> &Store {
        self.running().store()
    }

    fn target(&self) -> Target {
        Target::Local {
            socket: self.running().socket_path().to_path_buf(),
        }
    }

    async fn stop(&mut self) {
        self.running.take().unwrap().shutdown().await.unwrap();
    }

    /// Started again on the same state directory; returns once the check
    /// of the start has ended.
    async fn start(&mut self) {
        let running = ship_daemon::start(&self.config).await.unwrap();
        tokio::time::timeout(TIMEOUT, running.boot_checked())
            .await
            .expect("the check after the start ends");
        self.running = Some(running);
    }

    async fn post(&self, path: &str, key: &str, body: Value) -> Operation {
        let headers = [
            ("content-type", "application/json"),
            ("idempotency-key", key),
        ];
        let r = client::post(
            &self.target(),
            path,
            &headers,
            RequestBody::bytes(body.to_string().into_bytes()),
            TIMEOUT,
        )
        .await
        .unwrap();
        let json: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(r.status, 202, "{json}");
        let id: OperationId = json["id"].as_str().unwrap().parse().unwrap();
        finished(self.store(), id).await
    }

    async fn recover_operations(&self, env: EnvironmentId) -> Vec<Operation> {
        self.store()
            .list_operations(env)
            .await
            .unwrap()
            .into_iter()
            .filter(|o| o.kind == RECOVER_KIND)
            .collect()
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
    config.recover = Settings {
        settle: Duration::from_secs(60),
        poll: Duration::from_millis(500),
        attempts: 3,
        backoff: Duration::from_secs(2),
    };
    config.tailnet = Arc::new(StaticTailnet(None));
    let mut d = Daemon {
        _dir: dir,
        config,
        running: None,
    };
    d.start().await;
    d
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

/// Uploads [`COMPOSE`] to project `slug` and deploys it, confirmed.
async fn deploy(d: &Daemon, slug: &str) -> EnvironmentId {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("compose.yaml"), COMPOSE).unwrap();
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
        &d.target(),
        &format!("/api/v1/projects/{slug}/uploads"),
        &headers,
        RequestBody::bytes(stream),
        TIMEOUT,
    )
    .await
    .unwrap();
    let json: Value = serde_json::from_slice(&r.body).unwrap();
    assert!(r.status == 201 || r.status == 200, "{json}");
    let rev = json["revision_id"].as_str().unwrap();
    let body = json!({ "revision_id": rev, "confirm": true });
    let op = d
        .post(
            &format!("/api/v1/projects/{slug}/deployments"),
            "deploy",
            body,
        )
        .await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    d.store()
        .get_or_create_project(&Slug::parse(slug).unwrap())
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

fn inspect(container: &str, format: &str) -> String {
    docker(&["inspect", "--format", format, container])
}

fn health(container: &str) -> String {
    inspect(container, "{{.State.Health.Status}}")
}

fn started_at(container: &str) -> String {
    inspect(container, "{{.State.StartedAt}}")
}

/// Waits until `container`'s health is `want`.
async fn health_is(container: &str, want: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let now = health(container);
        if now == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{container} stayed {now}, not {want}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn down(env: EnvironmentId) {
    let _ = compose::down(
        &Runner::docker(),
        &ComposeProject::new(env),
        TIMEOUT,
        &mut |_: ship_docker::Line| {},
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real Docker Engine; run by the CI docker job"]
async fn a_dependent_docker_started_too_early_serves_again_after_the_next_start() {
    let mut d = daemon().await;
    let env = deploy(&d, "boot-early").await;
    let project = ComposeProject::new(env);
    let db = format!("{}-db-1", project.name());
    let app = format!("{}-app-1", project.name());
    assert_eq!(docker(&["exec", &app, "cat", "/shared/app"]), "ok");

    // A container Ship did not create, with a Compose service label and
    // failing: never touched.
    let foreign = format!("ship-test-foreign-{}", std::process::id());
    docker(&[
        "run",
        "-d",
        "--name",
        &foreign,
        "--label",
        "com.docker.compose.service=app",
        "--health-cmd",
        "false",
        "--health-interval",
        "1s",
        "busybox:1.36",
        "sleep",
        "600",
    ]);

    d.stop().await;
    // What a boot does: both started at once, whatever depends_on says.
    docker(&["stop", "-t", "1", &app, &db]);
    docker(&["start", &db, &app]);
    health_is(&app, "unhealthy").await;
    health_is(&foreign, "unhealthy").await;
    let db_started = started_at(&db);
    let foreign_started = started_at(&foreign);

    d.start().await;

    let ops = d.recover_operations(env).await;
    assert_eq!(ops.len(), 1, "{ops:?}");
    assert_eq!(ops[0].phase, OperationPhase::Succeeded, "{:?}", ops[0]);
    assert_eq!(health(&app), "healthy");
    let record = docker(&["exec", &app, "cat", "/shared/app"]);
    assert_eq!(record.lines().last(), Some("ok"), "{record}");
    assert_eq!(started_at(&db), db_started, "db was not restarted");
    assert_eq!(started_at(&foreign), foreign_started);
    assert_eq!(inspect(&foreign, "{{.State.Running}}"), "true");

    let _ = docker(&["rm", "-f", &foreign]);
    d.stop().await;
    down(env).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real Docker Engine; run by the CI docker job"]
async fn a_project_docker_brought_up_healthy_gets_nothing() {
    let mut d = daemon().await;
    let env = deploy(&d, "boot-healthy").await;
    let project = ComposeProject::new(env);
    let db = format!("{}-db-1", project.name());
    let app = format!("{}-app-1", project.name());

    d.stop().await;
    docker(&["stop", "-t", "1", &app, &db]);
    docker(&["start", &db]);
    health_is(&db, "healthy").await;
    docker(&["start", &app]);
    health_is(&app, "healthy").await;
    let started = (started_at(&db), started_at(&app));

    d.start().await;

    assert!(d.recover_operations(env).await.is_empty());
    assert_eq!((started_at(&db), started_at(&app)), started);

    d.stop().await;
    down(env).await;
}
