//! A daemon in a child process, for tests that kill it with SIGKILL.
//!
//! The child is the test binary itself, run on one ignored entry test
//! (`ENTRY` in the calling file) with the test's directory and `docker` in
//! its environment. The entry rebuilds the test's [`Config`] from them,
//! starts the daemon, prints [`READY`] and blocks until it is killed. When
//! [`Child::kill`] returns, the process has been reaped, so the kernel has
//! closed its listeners: the socket refuses connections and a new daemon
//! on the same config starts.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

use ship_daemon::Config;

/// The test's directory, which the child's config is built under.
const DIR_ENV: &str = "SHIP_TEST_CHILD_DIR";
/// The `docker` the child's config runs.
const DOCKER_ENV: &str = "SHIP_TEST_CHILD_DOCKER";
/// The line the child prints once its daemon is serving.
const READY: &str = "ship-test-child: ready";

/// A running child daemon; killed on drop if not before.
pub struct Child {
    process: Option<std::process::Child>,
    /// Kept open so the child never writes to a closed pipe.
    _stdout: BufReader<ChildStdout>,
    /// Never written; closed when this process dies however it dies,
    /// which ends the child (see [`serve`]).
    _stdin: ChildStdin,
}

/// Runs the entry test `entry` of this test binary as a daemon over
/// `dir` and `docker`, and returns once it serves.
pub fn spawn(entry: &str, dir: &Path, docker: &Path) -> Child {
    let mut process = Command::new(std::env::current_exe().unwrap())
        .args([
            entry,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(DIR_ENV, dir)
        .env(DOCKER_ENV, docker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdin = process.stdin.take().unwrap();
    let mut stdout = BufReader::new(process.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        let n = stdout.read_line(&mut line).unwrap();
        if n == 0 {
            let status = process.wait().unwrap();
            panic!("the child daemon exited before it served: {status}");
        }
        // After libtest's `test <entry> ... `, which has no newline.
        if line.trim_end().ends_with(READY) {
            break;
        }
    }
    Child {
        process: Some(process),
        _stdout: stdout,
        _stdin: stdin,
    }
}

impl Child {
    /// SIGKILL, then waits until the process is reaped.
    pub fn kill(mut self) {
        let mut process = self.process.take().expect("killed once");
        process.kill().unwrap();
        let status = process.wait().unwrap();
        assert!(!status.success(), "killed, not exited: {status}");
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// The body of the entry test: outside a child, nothing; in one, starts
/// the daemon on `config(dir, docker)`, prints [`READY`] and never returns.
/// The child exits when its stdin closes, so a test process that dies
/// without killing it (a harness timeout) leaves no daemon behind.
pub fn serve(config: impl FnOnce(&Path, &Path) -> Config) {
    let (Some(dir), Some(docker)) = (std::env::var_os(DIR_ENV), std::env::var_os(DOCKER_ENV))
    else {
        return;
    };
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(1);
    });
    let config = config(&PathBuf::from(dir), &PathBuf::from(docker));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let _running = ship_daemon::start(&config).await.unwrap();
        println!("{READY}");
        std::future::pending::<()>().await;
    });
}
