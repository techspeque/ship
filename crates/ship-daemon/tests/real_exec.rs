//! `ship exec` against the real Docker Engine (feat-0002): a command's
//! output, both streams, and its exit code come back; what it writes stays
//! in the container; a word that looks like a Docker flag reaches the
//! command. Ignored by `make verify`; CI's `docker` job runs it with
//! `--ignored`.

mod common;

use std::path::PathBuf;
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
  web:
    image: busybox:1.36
    command: ["sh", "-c", "trap 'exit 0' TERM; while true; do sleep 1; done"]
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

    async fn post(&self, path: &str, key: &str, body: Value) -> Operation {
        let headers = [
            ("content-type", "application/json"),
            ("idempotency-key", key),
        ];
        let r = client::post(
            &self.target,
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

    async fn exit_code(&self, op: OperationId) -> Value {
        let path = format!("/api/v1/operations/{op}/exec");
        let r = client::get(&self.target, &path, TIMEOUT).await.unwrap();
        let json: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(r.status, 200, "{json}");
        json["exit_code"].clone()
    }

    async fn logs(&self, op: OperationId) -> Vec<String> {
        self.store()
            .events_after(op, 0)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.event_type == "log")
            .map(|e| e.message)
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

async fn upload(d: &Daemon) -> RevisionId {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real Docker Engine; run by the CI docker job"]
async fn a_command_runs_in_the_running_container_and_its_exit_code_comes_back() {
    let d = daemon().await;
    let rev = upload(&d).await;
    let body = json!({ "revision_id": rev.to_string(), "confirm": true });
    let op = d
        .post("/api/v1/projects/app/deployments", "deploy", body)
        .await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");

    // Output on both streams, a file written, and a non-zero exit.
    let script = "echo hi; echo err >&2; touch /tmp/migrated; exit 4";
    let op = d
        .post(
            "/api/v1/projects/app/exec",
            "exec-1",
            json!({ "command": ["sh", "-c", script] }),
        )
        .await;
    assert_eq!(op.phase, OperationPhase::Failed, "{op:?}");
    assert_eq!(op.failure_code.as_deref(), Some("command_failed"));
    assert_eq!(op.failure_message.as_deref(), Some("the command exited 4"));
    assert_eq!(d.exit_code(op.id).await, 4);
    let logs = d.logs(op.id).await;
    assert!(logs.contains(&"hi".to_owned()), "{logs:?}");
    assert!(logs.contains(&"err".to_owned()), "{logs:?}");

    // The file is there for the next command, which exits 0.
    let op = d
        .post(
            "/api/v1/projects/app/exec?service=web",
            "exec-2",
            json!({ "command": ["test", "-f", "/tmp/migrated"] }),
        )
        .await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    assert_eq!(d.exit_code(op.id).await, 0);

    // A word that looks like a Docker flag is the command's argument.
    let op = d
        .post(
            "/api/v1/projects/app/exec",
            "exec-3",
            json!({ "command": ["echo", "--privileged", "-it"] }),
        )
        .await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    assert_eq!(d.logs(op.id).await, ["--privileged -it"]);

    // No such program: Docker's own code comes back as the exit code.
    let op = d
        .post(
            "/api/v1/projects/app/exec",
            "exec-4",
            json!({ "command": ["/nonexistent/ship-test"] }),
        )
        .await;
    assert_eq!(op.failure_code.as_deref(), Some("command_failed"));
    let code = d.exit_code(op.id).await.as_i64().unwrap();
    assert!((126..=127).contains(&code), "{code}");

    let project = ComposeProject::new(environment(&d).await);
    let _ = compose::down(
        &Runner::docker(),
        &project,
        TIMEOUT,
        &mut |_: ship_docker::Line| {},
    )
    .await;
}
