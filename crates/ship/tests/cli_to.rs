//! `--to TARGET` on every client command that talks to a daemon, from the
//! built binary (feat-0003): an unknown name is a usage error, the named
//! target is the one dialled and never the current one, and the current
//! target is not changed.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const SHIP: &str = env!("CARGO_BIN_EXE_ship");

/// Records its argv, one call per line, and fails as an unreachable host.
const FAKE_SSH: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_SSH_ARGV"
echo "ssh: connect to host: Connection refused" >&2
exit 255
"#;

/// Every client command that talks to a daemon, by family, with what each
/// needs to reach its daemon; `--to` is appended.
fn commands() -> Vec<(&'static str, Vec<&'static str>)> {
    vec![
        ("read", vec!["host"]),
        ("read", vec!["projects"]),
        ("read", vec!["status", "app"]),
        ("read", vec!["deployments", "app"]),
        ("read", vec!["logs", "app"]),
        ("lifecycle", vec!["start", "app"]),
        ("lifecycle", vec!["stop", "app/web"]),
        ("lifecycle", vec!["restart", "app"]),
        ("lifecycle", vec!["redeploy", "app"]),
        ("lifecycle", vec!["remove", "app", "--confirm"]),
        ("config", vec!["settings", "get", "publish.address"]),
        ("config", vec!["settings", "set", "publish.address", "auto"]),
        ("config", vec!["vars", "set", "K=v", "--project", "app"]),
        ("config", vec!["vars", "unset", "K", "--project", "app"]),
        ("config", vec!["vars", "list", "--project", "app"]),
        (
            "config",
            vec!["secrets", "set", "K", "--stdin", "--project", "app"],
        ),
        ("config", vec!["secrets", "unset", "K", "--project", "app"]),
        ("config", vec!["secrets", "list", "--project", "app"]),
        ("open", vec!["open", "--no-browser"]),
    ]
}

/// `exec` takes its command after `--`, so `--to` goes before it.
const EXEC: [&str; 4] = ["exec", "app", "--", "true"];

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let env = Env {
            dir: tempfile::tempdir().unwrap(),
        };
        let bin = env.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let ssh = bin.join("ssh");
        fs::write(&ssh, FAKE_SSH).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(env.config().parent().unwrap()).unwrap();
        env
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn config(&self) -> PathBuf {
        self.path().join("cfg").join("config.json")
    }

    fn argv_file(&self) -> PathBuf {
        self.path().join("ssh-argv")
    }

    fn write_config(&self, cfg: &serde_json::Value) {
        fs::write(self.config(), cfg.to_string()).unwrap();
    }

    /// Runs `ship args --to to --timeout 10`, both before any `--`, with
    /// "value\n" on stdin for `secrets set --stdin`.
    fn run_to(&self, args: &[&str], to: &str) -> Output {
        let split = args.iter().position(|a| *a == "--").unwrap_or(args.len());
        let mut argv: Vec<&str> = args[..split].to_vec();
        argv.extend(["--to", to, "--timeout", "10"]);
        argv.extend(&args[split..]);
        let path = format!(
            "{}:{}",
            self.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut child = Command::new(SHIP)
            .args(&argv)
            .env("PATH", path)
            .env("SHIP_CONFIG", self.config())
            .env("FAKE_SSH_ARGV", self.argv_file())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that does not read stdin may have exited already.
        let _ = child.stdin.take().unwrap().write_all(b"value\n");
        child.wait_with_output().unwrap()
    }
}

fn all_commands() -> Vec<(&'static str, Vec<&'static str>)> {
    let mut all = commands();
    all.push(("lifecycle", EXEC.to_vec()));
    all
}

fn show(out: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A target name not in the config is a usage error with push's message,
/// for every command; nothing is dialled and the config is unchanged.
#[test]
fn an_unknown_target_is_a_usage_error_for_every_command() {
    let env = Env::new();
    env.write_config(&serde_json::json!({
        "current": "t",
        "targets": { "t": { "url": "ssh://u@current-host" } },
    }));
    let before = fs::read(env.config()).unwrap();
    for (family, args) in all_commands() {
        let out = env.run_to(&args, "nowhere");
        assert_eq!(
            out.status.code(),
            Some(2),
            "{family} {args:?}\n{}",
            show(&out)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("no target named `nowhere`"),
            "{family} {args:?}\n{}",
            show(&out)
        );
    }
    assert!(!env.argv_file().exists(), "nothing is dialled");
    assert_eq!(fs::read(env.config()).unwrap(), before);
}

/// With `--to lab`, every command dials lab's host and never the current
/// target's; the config is unchanged.
#[test]
fn the_named_target_is_dialled_not_the_current_one() {
    let env = Env::new();
    env.write_config(&serde_json::json!({
        "current": "t",
        "targets": {
            "t": { "url": "ssh://u@current-host" },
            "lab": { "url": "ssh://u@lab-host" },
        },
    }));
    let before = fs::read(env.config()).unwrap();
    for (family, args) in all_commands() {
        let _ = fs::remove_file(env.argv_file());
        let out = env.run_to(&args, "lab");
        assert_ne!(
            out.status.code(),
            Some(0),
            "{family} {args:?}\n{}",
            show(&out)
        );
        let argv = fs::read_to_string(env.argv_file())
            .unwrap_or_else(|_| panic!("{family} {args:?} dialled nothing\n{}", show(&out)));
        assert!(argv.contains("lab-host"), "{family} {args:?}: {argv}");
        assert!(!argv.contains("current-host"), "{family} {args:?}: {argv}");
    }
    assert_eq!(fs::read(env.config()).unwrap(), before);
}

/// With current target `t` on one absent socket and `lab` on another,
/// every command fails naming lab's socket and never `t`'s; the config is
/// unchanged.
#[test]
fn the_named_local_socket_is_dialled_not_the_current_one() {
    let env = Env::new();
    let current = env.path().join("current.sock");
    let lab = env.path().join("lab.sock");
    env.write_config(&serde_json::json!({
        "current": "t",
        "targets": {
            "t": { "url": "local", "socket": current },
            "lab": { "url": "local", "socket": lab },
        },
    }));
    let before = fs::read(env.config()).unwrap();
    let (current, lab) = (current.display().to_string(), lab.display().to_string());
    for (family, args) in all_commands() {
        let out = env.run_to(&args, "lab");
        assert_ne!(
            out.status.code(),
            Some(0),
            "{family} {args:?}\n{}",
            show(&out)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&lab), "{family} {args:?}\n{}", show(&out));
        assert!(!err.contains(&current), "{family} {args:?}\n{}", show(&out));
    }
    assert_eq!(fs::read(env.config()).unwrap(), before);
}

/// A daemon running in-process on its own runtime; shut down on drop.
struct Daemon {
    rt: tokio::runtime::Runtime,
    running: Option<ship_daemon::Running>,
    socket: PathBuf,
}

impl Daemon {
    fn start(dir: &Path) -> Daemon {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let config = ship_daemon::Config {
            state_dir: dir.join("state"),
            socket_path: dir.join("ship.sock"),
            port: 0,
            ..ship_daemon::Config::new(ship_daemon::Redactor::new())
        };
        let running = rt.block_on(ship_daemon::start(&config)).unwrap();
        let socket = running.socket_path().to_path_buf();
        Daemon {
            rt,
            running: Some(running),
            socket,
        }
    }
}

impl Daemon {
    fn store(&self) -> &ship_store::Store {
        self.running.as_ref().unwrap().store()
    }

    /// The kinds of the operations on project `app`'s environment, oldest
    /// first; none when the project does not exist.
    fn operation_kinds(&self) -> Vec<String> {
        self.rt.block_on(async {
            let projects = self.store().list_projects().await.unwrap();
            if !projects.iter().any(|p| p.slug.as_str() == "app") {
                return Vec::new();
            }
            let slug = ship_core::Slug::parse("app").unwrap();
            let env = self.store().get_or_create_project(&slug).await.unwrap();
            let mut kinds: Vec<String> = self
                .store()
                .list_operations(env.environment.id)
                .await
                .unwrap()
                .into_iter()
                .map(|o| o.kind)
                .collect();
            kinds.reverse();
            kinds
        })
    }

    fn project_count(&self) -> usize {
        self.rt
            .block_on(self.store().list_projects())
            .unwrap()
            .len()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            let _ = self.rt.block_on(running.shutdown());
        }
    }
}

/// A daemon reached only through `--to` answers, while the current target
/// points at no daemon; with no current target at all, too.
#[test]
fn a_daemon_reached_only_through_to_answers() {
    let env = Env::new();
    let daemon = Daemon::start(env.path());
    let absent = env.path().join("absent.sock");
    let with_current = serde_json::json!({
        "current": "t",
        "targets": {
            "t": { "url": "local", "socket": absent },
            "lab": { "url": "local", "socket": daemon.socket },
        },
    });
    let without_current = serde_json::json!({
        "targets": { "lab": { "url": "local", "socket": daemon.socket } },
    });
    for (cfg, has_current) in [(with_current, true), (without_current, false)] {
        env.write_config(&cfg);
        let before = fs::read(env.config()).unwrap();
        for args in [
            vec!["projects", "-o", "json"],
            vec!["host", "-o", "json"],
            vec!["settings", "get", "publish.address"],
        ] {
            let out = env.run_to(&args, "lab");
            assert_eq!(out.status.code(), Some(0), "{args:?}\n{}", show(&out));
        }
        if has_current {
            // Without `--to`, the current target is used, and has no daemon.
            let out = Command::new(SHIP)
                .args(["projects", "--timeout", "5"])
                .env("SHIP_CONFIG", env.config())
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(1), "{}", show(&out));
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains(&absent.display().to_string()), "{err}");
        }
        assert_eq!(fs::read(env.config()).unwrap(), before);
    }
}

/// fix-0016 (gate run 2, R7): each write command the gate did not run with
/// `--to` acts on the named target's daemon, and the current target's
/// daemon and the client config stay as they were.
#[test]
fn the_write_commands_act_on_the_named_target_only() {
    let env = Env::new();
    let (home_dir, lab_dir) = (env.path().join("home"), env.path().join("lab"));
    fs::create_dir(&home_dir).unwrap();
    fs::create_dir(&lab_dir).unwrap();
    let home = Daemon::start(&home_dir);
    let lab = Daemon::start(&lab_dir);
    // A project exists once pushed; lab's is recorded directly.
    let slug = ship_core::Slug::parse("app").unwrap();
    lab.rt
        .block_on(lab.store().get_or_create_project(&slug))
        .unwrap();
    env.write_config(&serde_json::json!({
        "current": "home",
        "targets": {
            "home": { "url": "local", "socket": home.socket },
            "lab": { "url": "local", "socket": lab.socket },
        },
    }));
    let before = fs::read(env.config()).unwrap();
    // `ship args`, on the current target unless `to` names one.
    let run = |args: &[&str], to: Option<&str>| -> Output {
        match to {
            Some(to) => env.run_to(args, to),
            None => Command::new(SHIP)
                .args(args)
                .args(["--timeout", "10"])
                .env("SHIP_CONFIG", env.config())
                .output()
                .unwrap(),
        }
    };
    let ok = |args: &[&str], to: Option<&str>| -> String {
        let out = run(args, to);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?} {to:?}\n{}",
            show(&out)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let vars = |to: Option<&str>| ok(&["vars", "list", "--project", "app"], to);
    let secrets = |to: Option<&str>| ok(&["secrets", "list", "--project", "app"], to);
    let address = |to: Option<&str>| ok(&["settings", "get", "publish.address"], to);
    let home_address = address(None);

    // vars set, then unset.
    ok(
        &["vars", "set", "FIX16_VAR=v", "--project", "app"],
        Some("lab"),
    );
    assert!(vars(Some("lab")).contains("FIX16_VAR"));
    ok(
        &["vars", "unset", "FIX16_VAR", "--project", "app"],
        Some("lab"),
    );
    assert!(!vars(Some("lab")).contains("FIX16_VAR"));

    // secrets unset (set first, with `--to` as the gate ran it).
    ok(
        &[
            "secrets",
            "set",
            "FIX16_SECRET",
            "--stdin",
            "--project",
            "app",
        ],
        Some("lab"),
    );
    assert!(secrets(Some("lab")).contains("FIX16_SECRET"));
    ok(
        &["secrets", "unset", "FIX16_SECRET", "--project", "app"],
        Some("lab"),
    );
    assert!(!secrets(Some("lab")).contains("FIX16_SECRET"));

    // settings set.
    ok(
        &["settings", "set", "publish.address", "127.0.0.1"],
        Some("lab"),
    );
    assert!(address(Some("lab")).contains("127.0.0.1"));
    assert_eq!(address(None), home_address);

    // start and redeploy: nothing is deployed, so each fails, as an
    // operation recorded on lab.
    let ops_before = lab.operation_kinds();
    for action in ["start", "redeploy"] {
        let out = run(&[action, "app"], Some("lab"));
        assert_ne!(out.status.code(), Some(0), "{action}\n{}", show(&out));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("nothing is deployed"),
            "{action}\n{}",
            show(&out)
        );
    }
    let ops = lab.operation_kinds();
    assert_eq!(ops[..ops_before.len()], ops_before[..]);
    assert_eq!(ops[ops_before.len()..], ["start", "redeploy"], "{ops:?}");

    // The current target's daemon saw none of it; the config is as it was.
    assert_eq!(home.project_count(), 0);
    assert!(home.operation_kinds().is_empty());
    assert_eq!(fs::read(env.config()).unwrap(), before);
}
