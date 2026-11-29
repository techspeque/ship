//! `ship exec` (feat-0002) through the daemon's API, against a fake
//! `docker` that records every invocation in `$FAKE_DIR/log`:
//!
//! - `ps` prints `$FAKE_DIR/ids`; `container inspect` prints
//!   `$FAKE_DIR/inspect.json` (Ship's labels decide what is selected);
//! - `container exec` logs `[exec-start]`, prints `$FAKE_DIR/exec_out` to
//!   stdout and `warning` to stderr, sleeps `$FAKE_DIR/exec_sleep` seconds
//!   if it exists, logs `[exec-end]` and exits `$FAKE_DIR/exec_exit` (0).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};
use ship_core::{DesiredState, OperationId, OperationPhase, ReleaseId, ServiceKind, Slug};
use ship_daemon::Config;
use ship_docker::Runner;
use ship_net::Target;
use ship_net::client::{self, RequestBody};
use ship_store::{Environment, NewService, Operation, Project, Service, Store};

const TIMEOUT: Duration = Duration::from_secs(30);
/// Set as a project secret through the API, then passed in the command and
/// printed by it.
const SECRET: &str = "hunter2-exec-secret-5be1";

const FAKE: &str = r##"#!/bin/sh
d="$FAKE_DIR"
line=""
for a in "$@"; do line="$line[$a]"; done
printf '%s\n' "$line" >> "$d/log"
case "$1" in
  ps) cat "$d/ids" 2>/dev/null; exit 0;;
  network) exit 0;;
  container)
    case "$2" in
      inspect) cat "$d/inspect.json"; exit 0;;
      exec)
        echo "[exec-start]" >> "$d/log"
        cat "$d/exec_out" 2>/dev/null
        echo "warning" >&2
        if [ -f "$d/exec_sleep" ]; then sleep "$(cat "$d/exec_sleep")"; fi
        echo "[exec-end]" >> "$d/log"
        exit "$(cat "$d/exec_exit" 2>/dev/null || echo 0)";;
    esac
    exit 64;;
  *) exit 64;;
esac
"##;

fn script() -> &'static Path {
    static PATH: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &PATH
        .get_or_init(|| {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("docker.src");
            fs::write(&source, FAKE).unwrap();
            let path = dir.path().join("docker");
            // Copied by a child, so this process never holds the executed
            // file open for writing (ETXTBSY).
            let status = std::process::Command::new("cp")
                .arg(&source)
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            (dir, path)
        })
        .1
}

const WEB_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WORKER_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Fixture {
    _dir: tempfile::TempDir,
    config: Config,
    fake: PathBuf,
    target: Target,
    running: ship_daemon::Running,
}

struct Seeded {
    project: Project,
    env: Environment,
    web: Service,
}

impl Fixture {
    fn store(&self) -> &Store {
        self.running.store()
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

    fn execs(&self) -> Vec<String> {
        self.invocations()
            .into_iter()
            .filter(|l| l.starts_with("[container][exec]"))
            .collect()
    }

    async fn post(&self, path: &str, key: &str, body: Value) -> (u16, Value) {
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
        (r.status, serde_json::from_slice(&r.body).unwrap())
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let r = client::get(&self.target, path, TIMEOUT).await.unwrap();
        (r.status, serde_json::from_slice(&r.body).unwrap())
    }

    /// Posts an exec and returns its operation id, `202` asserted.
    async fn submit(&self, query: &str, key: &str, command: &[&str]) -> OperationId {
        let path = format!("/api/v1/projects/my-app/exec{query}");
        let (status, json) = self.post(&path, key, json!({ "command": command })).await;
        assert_eq!(status, 202, "{json}");
        assert_eq!(json["kind"], "exec");
        json["id"].as_str().unwrap().parse().unwrap()
    }

    async fn exec(&self, query: &str, key: &str, command: &[&str]) -> Operation {
        let op = self.submit(query, key, command).await;
        finished(self.store(), op).await
    }

    /// Everything the daemon stored or answers about `op`, as text.
    async fn record_of(&self, op: OperationId) -> String {
        let events = self.store().events_after(op, 0).await.unwrap();
        let log = fs::read_to_string(
            self.config
                .state_dir
                .join("operations")
                .join(format!("{op}.log")),
        )
        .unwrap_or_default();
        let (_, view) = self.get(&format!("/api/v1/operations/{op}")).await;
        let (_, exec) = self.get(&format!("/api/v1/operations/{op}/exec")).await;
        let audit = self.store().list_audit_events().await.unwrap();
        format!("{events:?}\n{log}\n{view}\n{exec}\n{audit:?}")
    }
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("fake");
    fs::create_dir(&fake).unwrap();
    let mut config = common::config(dir.path());
    config.docker = Runner::new(script()).env("FAKE_DIR", &fake);
    let running = ship_daemon::start(&config).await.unwrap();
    let target = Target::Local {
        socket: running.socket_path().to_path_buf(),
    };
    Fixture {
        _dir: dir,
        config,
        fake,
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
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn refused(op: &Operation, code: &str) {
    assert_eq!(op.phase, OperationPhase::Failed, "{op:?}");
    assert_eq!(op.failure_code.as_deref(), Some(code), "{op:?}");
}

/// `my-app` with `web` (and `worker` when `two`), each with a running
/// container in the fake.
async fn seed(f: &Fixture, two: bool) -> Seeded {
    let store = f.store();
    let ensured = store
        .get_or_create_project(&Slug::parse("my-app").unwrap())
        .await
        .unwrap();
    let env = ensured.environment;
    let mut services = Vec::new();
    for name in if two {
        &["web", "worker"][..]
    } else {
        &["web"][..]
    } {
        services.push(
            store
                .create_service(
                    env.id,
                    &NewService {
                        name: (*name).to_owned(),
                        kind: ServiceKind::Web,
                        port: None,
                    },
                )
                .await
                .unwrap(),
        );
    }
    let s = Seeded {
        project: ensured.project,
        env,
        web: services[0].clone(),
    };
    let ids = [WEB_ID, WORKER_ID];
    f.control("ids", &ids[..services.len()].join("\n"));
    set_containers(f, &s, &services, "running");
    s
}

fn set_containers(f: &Fixture, s: &Seeded, services: &[Service], status: &str) {
    let rel = ReleaseId::from_parts(1_700_000_000_000, 9).unwrap();
    let ids = [WEB_ID, WORKER_ID];
    let inspect: Vec<Value> = services
        .iter()
        .zip(ids)
        .map(|(svc, id)| {
            json!({
                "Id": id,
                "Name": format!("/{}-{}-1", s.env.compose_project(), svc.name),
                "RestartCount": 0,
                "State": { "Status": status, "ExitCode": 0, "OOMKilled": false },
                "Config": { "Labels": {
                    "dev.ship.project": s.project.id.to_string(),
                    "dev.ship.environment": s.env.id.to_string(),
                    "dev.ship.service": svc.id.to_string(),
                    "dev.ship.release": rel.to_string(),
                    "com.docker.compose.service": svc.name,
                }},
            })
        })
        .collect();
    f.control("inspect.json", &Value::Array(inspect).to_string());
}

/// Stores `SECRET` as a project secret through the API, which registers it
/// with the redactor.
async fn set_secret(f: &Fixture) {
    let (status, json) = f
        .post(
            "/api/v1/projects/my-app/secrets",
            "secret-1",
            json!({ "name": "TOKEN", "value": SECRET }),
        )
        .await;
    assert_eq!(status, 202, "{json}");
    let op: OperationId = json["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        finished(f.store(), op).await.phase,
        OperationPhase::Succeeded
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_runs_in_the_only_service_and_its_output_and_exit_code_come_back() {
    let f = fixture().await;
    let s = seed(&f, false).await;
    set_secret(&f).await;
    f.control("exec_out", &format!("migrated 3 tables\ntoken={SECRET}\n"));

    // No service named: the only one.
    let op = f
        .exec("", "exec-1", &["./migrate", "--privileged", SECRET])
        .await;
    assert_eq!(op.phase, OperationPhase::Succeeded, "{op:?}");
    assert_eq!(op.kind, "exec");
    assert_eq!(op.environment_id, Some(s.env.id));

    // Docker was asked for `container exec -- <id> <words>`: every word
    // after the id, none of them a flag of Docker's.
    let execs = f.execs();
    assert_eq!(execs.len(), 1, "{execs:?}");
    assert_eq!(
        execs[0],
        format!("[container][exec][--][{WEB_ID}][./migrate][--privileged][{SECRET}]")
    );

    // The output is in the operation's events, both streams, as it came.
    let events = f.store().events_after(op.id, 0).await.unwrap();
    let logs: Vec<&str> = events
        .iter()
        .filter(|e| e.event_type == "log")
        .map(|e| e.message.as_str())
        .collect();
    assert!(logs.contains(&"migrated 3 tables"), "{logs:?}");
    assert!(logs.contains(&"warning"), "{logs:?}");
    assert!(logs.iter().any(|l| l.starts_with("token=")), "{logs:?}");
    let started = events
        .iter()
        .find(|e| e.event_type == "phase_started")
        .unwrap();
    assert_eq!(started.phase, OperationPhase::Deploying);
    assert!(
        started
            .message
            .starts_with("running `./migrate --privileged ")
            && started.message.contains(" in web (container "),
        "{}",
        started.message
    );

    // The exit code and where it ran.
    let (status, view) = f.get(&format!("/api/v1/operations/{}/exec", op.id)).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["exit_code"], 0);
    assert_eq!(view["operation_id"], op.id.to_string());
    assert_eq!(view["service"]["name"], "web");
    assert_eq!(view["service"]["id"], s.web.id.to_string());
    assert_eq!(view["environment"]["name"], "development");
    assert_eq!(view["project"]["slug"], "my-app");

    // One audit event naming the service and the command, redacted.
    let audit = f.store().list_audit_events().await.unwrap();
    let exec = audit.iter().find(|a| a.action == "exec").unwrap();
    assert_eq!(exec.target, s.web.id.to_string());
    let detail: Value = serde_json::from_str(exec.detail.as_deref().unwrap()).unwrap();
    assert_eq!(detail["service"], "web");
    assert_eq!(detail["environment"], "development");
    assert_eq!(detail["command"][0], "./migrate");
    assert_eq!(detail["command"][1], "--privileged");

    // The secret, in the command and in the output, is nowhere in the
    // record.
    let record = f.record_of(op.id).await;
    assert!(!record.contains(SECRET), "{record}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_zero_exit_fails_the_operation_and_is_returned() {
    let f = fixture().await;
    seed(&f, true).await;
    f.control("exec_exit", "3");
    f.control("exec_out", "no such table\n");
    let op = f
        .exec("?service=web", "exec-3", &["sh", "-c", "exit 3"])
        .await;
    refused(&op, "command_failed");
    assert_eq!(op.failure_message.as_deref(), Some("the command exited 3"));
    assert_eq!(op.failure_phase, Some(OperationPhase::Deploying));
    let (_, view) = f.get(&format!("/api/v1/operations/{}/exec", op.id)).await;
    assert_eq!(view["exit_code"], 3);
    assert_eq!(
        f.execs(),
        [format!("[container][exec][--][{WEB_ID}][sh][-c][exit 3]")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_are_refused_before_any_operation() {
    let f = fixture().await;
    seed(&f, true).await;
    let path = "/api/v1/projects/my-app/exec";
    let cases = [
        // Several services and none named.
        (path.to_owned(), json!({ "command": ["true"] }), 400),
        (
            format!("{path}?service=nope"),
            json!({ "command": ["true"] }),
            404,
        ),
        (
            format!("{path}?env=nope&service=web"),
            json!({ "command": ["true"] }),
            404,
        ),
        (
            "/api/v1/projects/nope/exec".to_owned(),
            json!({ "command": ["true"] }),
            404,
        ),
        (format!("{path}?service=web"), json!({ "command": [] }), 400),
        (
            format!("{path}?service=web"),
            json!({ "command": ["", "x"] }),
            400,
        ),
        (
            format!("{path}?service=web"),
            json!({ "cmd": ["true"] }),
            400,
        ),
    ];
    for (i, (path, body, want)) in cases.into_iter().enumerate() {
        let (status, json) = f.post(&path, &format!("bad-{i}"), body).await;
        assert_eq!(status, want, "{path}: {json}");
        assert_eq!(json["operation_id"], Value::Null, "{json}");
    }
    let (status, json) = f
        .post(path, "several", json!({ "command": ["true"] }))
        .await;
    assert_eq!(status, 400);
    let message = json["message"].as_str().unwrap();
    assert!(message.contains("web, worker"), "{message}");
    assert!(f.execs().is_empty());
    assert!(
        f.store()
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .all(|a| a.action != "exec")
    );
}

/// f-066: a body that does not deserialize is refused without echoing any
/// of its values, so a registered secret in it is not in the response.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_body_holding_a_secret_is_refused_without_it() {
    let f = fixture().await;
    seed(&f, false).await;
    set_secret(&f).await;
    let bodies = [
        json!({ "command": SECRET }),
        json!({ "command": [1, SECRET] }),
        json!({ "command": { SECRET: SECRET } }),
    ];
    for (i, body) in bodies.into_iter().enumerate() {
        let (status, json) = f
            .post(
                "/api/v1/projects/my-app/exec",
                &format!("malformed-{i}"),
                body,
            )
            .await;
        assert_eq!(status, 400, "{json}");
        assert_eq!(json["operation_id"], Value::Null, "{json}");
        assert!(!json.to_string().contains(SECRET), "{json}");
    }
    assert!(f.execs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_runs_in_a_stopped_or_removed_environment_or_service() {
    let f = fixture().await;
    let s = seed(&f, false).await;
    let store = f.store();

    store
        .set_service_desired_state(s.web.id, DesiredState::Stopped)
        .await
        .unwrap();
    let op = f.exec("?service=web", "svc-stopped", &["true"]).await;
    refused(&op, "conflict");
    assert!(
        op.failure_message
            .as_deref()
            .unwrap()
            .contains("ship start"),
        "{op:?}"
    );
    store
        .set_service_desired_state(s.web.id, DesiredState::Running)
        .await
        .unwrap();

    // No running container.
    set_containers(&f, &s, std::slice::from_ref(&s.web), "exited");
    let op = f.exec("?service=web", "no-container", &["true"]).await;
    refused(&op, "conflict");
    assert!(
        op.failure_message
            .as_deref()
            .unwrap()
            .contains("no running container"),
        "{op:?}"
    );
    set_containers(&f, &s, std::slice::from_ref(&s.web), "running");

    store
        .set_desired_state(s.env.id, DesiredState::Stopped)
        .await
        .unwrap();
    let op = f.exec("?service=web", "env-stopped", &["true"]).await;
    refused(&op, "conflict");

    store
        .set_desired_state(s.env.id, DesiredState::Removed)
        .await
        .unwrap();
    let op = f.exec("?service=web", "env-removed", &["true"]).await;
    refused(&op, "conflict");
    assert!(
        op.failure_message
            .as_deref()
            .unwrap()
            .contains("--recreate"),
        "{op:?}"
    );

    // Nothing ran, nothing was recorded or audited.
    assert!(f.execs().is_empty(), "{:?}", f.execs());
    let (status, _) = f.get(&format!("/api/v1/operations/{}/exec", op.id)).await;
    assert_eq!(status, 404);
    assert!(
        store
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .all(|a| a.action != "exec")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exec_waits_for_the_operation_ahead_of_it() {
    let f = fixture().await;
    seed(&f, false).await;
    f.control("exec_sleep", "1");
    let first = f.submit("", "first", &["sleep-one"]).await;
    let second = f.submit("", "second", &["after"]).await;
    assert_eq!(
        finished(f.store(), first).await.phase,
        OperationPhase::Succeeded
    );
    assert_eq!(
        finished(f.store(), second).await.phase,
        OperationPhase::Succeeded
    );
    let order: Vec<String> = f
        .invocations()
        .into_iter()
        .filter(|l| l.starts_with("[exec-") || l.starts_with("[container][exec]"))
        .map(|l| {
            if l.contains("[sleep-one]") {
                "first".to_owned()
            } else if l.contains("[after]") {
                "second".to_owned()
            } else {
                l
            }
        })
        .collect();
    assert_eq!(
        order,
        [
            "first",
            "[exec-start]",
            "[exec-end]",
            "second",
            "[exec-start]",
            "[exec-end]"
        ]
    );
}
