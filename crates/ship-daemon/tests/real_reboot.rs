//! A restart of the Docker Engine itself with the daemon down (feat-0004):
//! the Engine starts `db` and `app` at once under their `unless-stopped`
//! policy, `app` comes up unhealthy, and the next daemon start restarts it
//! in dependency order so it serves again with no person involved.
//!
//! It restarts the Engine, so it runs only when `SHIP_TEST_RESTART_DOCKER`
//! names the command that does that (CI's `docker` job sets `sudo systemctl
//! restart docker`), and with `--ignored`. It is the only test in this
//! binary, and cargo runs test binaries one after another, so no other test
//! has the Engine restarted under it. The project is `real_boot.rs`'s.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use ship_core::api::RECOVER_KIND;
use ship_core::{OperationId, OperationPhase, Slug};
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

fn config(dir: &std::path::Path) -> Config {
    let mut config = common::config(dir);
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
    config
}

fn target(running: &ship_daemon::Running) -> Target {
    Target::Local {
        socket: running.socket_path().to_path_buf(),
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

fn docker(args: &[&str]) -> (bool, String) {
    let out = Command::new("docker").args(args).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    )
}

fn health(container: &str) -> String {
    docker(&["inspect", "--format", "{{.State.Health.Status}}", container]).1
}

/// Waits until `check` holds, for up to two minutes.
async fn until(what: &str, check: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "restarts the Docker Engine; run by the CI docker job"]
async fn after_an_engine_restart_a_dependent_project_serves_again_without_a_person() {
    let Some(restart) = std::env::var("SHIP_TEST_RESTART_DOCKER")
        .ok()
        .filter(|c| !c.trim().is_empty())
    else {
        eprintln!("SHIP_TEST_RESTART_DOCKER is not set; the Engine is not restarted, skipped");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let running = ship_daemon::start(&config).await.unwrap();

    // Deploy, confirmed (the restart policies need it).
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
        &target(&running),
        "/api/v1/projects/reboot/uploads",
        &headers,
        RequestBody::bytes(stream),
        TIMEOUT,
    )
    .await
    .unwrap();
    let json: Value = serde_json::from_slice(&r.body).unwrap();
    assert!(r.status == 201 || r.status == 200, "{json}");
    let body = json!({ "revision_id": json["revision_id"], "confirm": true });
    let headers = [
        ("content-type", "application/json"),
        ("idempotency-key", "deploy"),
    ];
    let r = client::post(
        &target(&running),
        "/api/v1/projects/reboot/deployments",
        &headers,
        RequestBody::bytes(body.to_string().into_bytes()),
        TIMEOUT,
    )
    .await
    .unwrap();
    let json: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(r.status, 202, "{json}");
    let id: OperationId = json["id"].as_str().unwrap().parse().unwrap();
    let op = finished(running.store(), id).await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    let env = running
        .store()
        .get_or_create_project(&Slug::parse("reboot").unwrap())
        .await
        .unwrap()
        .environment
        .id;
    let project = ComposeProject::new(env);
    let app = format!("{}-app-1", project.name());
    running.shutdown().await.unwrap();

    // The Engine restarted with the daemon down.
    let mut words = restart.split_whitespace();
    let program = words.next().unwrap();
    let status = Command::new(program).args(words).status().unwrap();
    assert!(status.success(), "{restart}: {status}");
    until("Docker answers", || docker(&["version"]).0).await;
    until("app is unhealthy after the Engine started it", || {
        health(&app) == "unhealthy"
    })
    .await;

    let running = ship_daemon::start(&config).await.unwrap();
    tokio::time::timeout(TIMEOUT, running.boot_checked())
        .await
        .expect("the check after the start ends");
    let ops: Vec<Operation> = running
        .store()
        .list_operations(env)
        .await
        .unwrap()
        .into_iter()
        .filter(|o| o.kind == RECOVER_KIND)
        .collect();
    assert_eq!(ops.len(), 1, "{ops:?}");
    assert_eq!(ops[0].phase, OperationPhase::Succeeded, "{:?}", ops[0]);
    assert_eq!(health(&app), "healthy");
    let record = docker(&["exec", &app, "cat", "/shared/app"]).1;
    assert_eq!(record.lines().last(), Some("ok"), "{record}");

    running.shutdown().await.unwrap();
    let _ = compose::down(
        &Runner::docker(),
        &project,
        TIMEOUT,
        &mut |_: ship_docker::Line| {},
    )
    .await;
}
