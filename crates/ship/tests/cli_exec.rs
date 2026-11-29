//! `ship exec` from the built binary (feat-0002), against an in-process
//! daemon whose `docker` is the push tests' fake (`support/fake-docker.sh`)
//! behind a wrapper that answers `container exec` itself: it records the
//! call, prints one line to stdout and one to stderr, and exits
//! `$FAKE_DIR/exec_exit` (0).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use ship_docker::Runner;

const SHIP: &str = env!("CARGO_BIN_EXE_ship");
const BASE: &str = include_str!("support/fake-docker.sh");
const WRAPPER: &str = r#"#!/bin/sh
if [ "$1" = container ] && [ "$2" = exec ]; then
  line=""
  for a in "$@"; do line="$line[$a]"; done
  printf '%s\n' "$line" >> "$FAKE_DIR/log"
  echo "Applying 0001_initial... OK"
  echo "a warning" >&2
  exit "$(cat "$FAKE_DIR/exec_exit" 2>/dev/null || echo 0)"
fi
exec "$(dirname "$0")/docker-base" "$@"
"#;

struct Harness {
    dir: tempfile::TempDir,
    rt: tokio::runtime::Runtime,
    running: Option<ship_daemon::Running>,
}

impl Harness {
    fn new() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["fake", "bin", "work"] {
            fs::create_dir(dir.path().join(sub)).unwrap();
        }
        let bin = dir.path().join("bin");
        for (name, text) in [("docker-base", BASE), ("docker", WRAPPER)] {
            let path = bin.join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let config = ship_daemon::Config {
            state_dir: dir.path().join("state"),
            socket_path: dir.path().join("ship.sock"),
            port: 0,
            docker: Runner::new(bin.join("docker")).env("FAKE_DIR", dir.path().join("fake")),
            limits: ship_daemon::Limits {
                disk_watermark_bytes: 0,
                ..ship_daemon::Limits::default()
            },
            deploy: ship_daemon::DeploySettings {
                settle: Duration::from_millis(200),
                verify_timeout: Duration::from_secs(5),
                step_timeout: Duration::from_secs(30),
                poll: Duration::from_millis(50),
            },
            tailnet: Arc::new(ship_net::StaticTailnet(None)),
            observe_interval: Duration::from_secs(3600),
            ..ship_daemon::Config::new(ship_daemon::Redactor::new())
        };
        let running = rt.block_on(ship_daemon::start(&config)).unwrap();
        let cfg = json!({
            "current": "t",
            "targets": { "t": { "url": "local", "socket": running.socket_path() } },
        });
        fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
        Harness {
            dir,
            rt,
            running: Some(running),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(SHIP)
            .env("SHIP_CONFIG", self.path().join("config.json"))
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    }

    fn execs(&self) -> Vec<String> {
        fs::read_to_string(self.path().join("fake").join("log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("[container][exec]"))
            .map(str::to_owned)
            .collect()
    }

    fn push(&self) {
        let root = self.path().join("work").join("my-app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Dockerfile"), "FROM scratch\n").unwrap();
        let out = self.run(&["push", root.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            let _ = self.rt.block_on(running.shutdown());
        }
    }
}

fn show(out: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn exec_from_the_command_line() {
    let h = Harness::new();
    h.push();

    // The only service, by the project alone; the words after `--` reach
    // the command, flags included.
    let out = h.run(&["exec", "my-app", "--", "./migrate", "--up", "-v"]);
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    let mut lines: Vec<String> = stdout(&out).lines().map(str::to_owned).collect();
    lines.sort();
    assert_eq!(
        lines,
        ["Applying 0001_initial... OK", "a warning"],
        "{}",
        show(&out)
    );
    assert!(
        stderr(&out).contains("ship exec: running `./migrate --up -v` in web"),
        "{}",
        show(&out)
    );
    let execs = h.execs();
    assert_eq!(execs.len(), 1, "{execs:?}");
    assert!(
        execs[0].starts_with("[container][exec][--][")
            && execs[0].ends_with("][./migrate][--up][-v]"),
        "{execs:?}"
    );

    // A non-zero exit is the exit status, and `-o json` says so.
    fs::write(h.path().join("fake").join("exec_exit"), "3").unwrap();
    let out = h.run(&["exec", "my-app/web", "--", "false"]);
    assert_eq!(out.status.code(), Some(3), "{}", show(&out));
    assert!(
        stderr(&out).contains("(command_failed in deploying): the command exited 3"),
        "{}",
        show(&out)
    );
    let out = h.run(&["exec", "my-app/web", "-o", "json", "--", "false"]);
    assert_eq!(out.status.code(), Some(3), "{}", show(&out));
    let lines: Vec<Value> = stdout(&out)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let (last, events) = lines.split_last().unwrap();
    assert!(
        events.iter().all(|e| e["type"] == "event"),
        "{}",
        show(&out)
    );
    assert!(events.iter().any(|e| e["event"] == "log"), "{}", show(&out));
    assert_eq!(last["type"], "result");
    assert_eq!(last["status"], "failed");
    assert_eq!(last["exit_code"], 3);
    assert_eq!(last["service"]["name"], "web");
    assert_eq!(last["project"]["slug"], "my-app");
    assert_eq!(last["failure"]["code"], "command_failed");

    // Refused before it ran: 1, and `exit_code` null.
    let before = h.execs().len();
    let out = h.run(&["exec", "my-app/nope", "-o", "json", "--", "true"]);
    assert_eq!(out.status.code(), Some(1), "{}", show(&out));
    let last: Value = serde_json::from_str(stdout(&out).lines().last().unwrap()).unwrap();
    assert_eq!(last["exit_code"], Value::Null);
    assert_eq!(last["operation_id"], Value::Null);
    assert_eq!(last["failure"]["code"], "failed");
    let out = h.run(&["stop", "my-app"]);
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    let out = h.run(&["exec", "my-app", "--", "true"]);
    assert_eq!(out.status.code(), Some(1), "{}", show(&out));
    assert!(stderr(&out).contains("ship start"), "{}", show(&out));
    assert_eq!(h.execs().len(), before);
}

#[test]
fn usage_errors_send_nothing() {
    let h = Harness::new();
    for args in [
        &["exec", "my-app"][..],
        &["exec", "my-app", "ls"][..],
        &["exec", "my-app", "--"][..],
        &["exec", "my-app", "--", ""][..],
        &["exec", "My App", "--", "true"][..],
        &["exec", "my-app/a/b", "--", "true"][..],
    ] {
        let out = h.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", show(&out));
    }
    assert!(h.execs().is_empty());
}

#[test]
fn no_daemon_is_90() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({
        "current": "t",
        "targets": { "t": { "url": "local", "socket": dir.path().join("none.sock") } },
    });
    let config = dir.path().join("config.json");
    fs::write(&config, cfg.to_string()).unwrap();
    let out = Command::new(SHIP)
        .env("SHIP_CONFIG", &config)
        .stdin(Stdio::null())
        .args(["exec", "my-app", "--timeout", "2", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(90), "{}", show(&out));
}
