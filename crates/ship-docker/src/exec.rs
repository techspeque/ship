//! One command run in a running container (feat-0002): `container exec`
//! with no TTY and no stdin, its output streamed line by line.

use std::time::Duration;

use crate::argv;
use crate::error::DockerError;
use crate::runner::Runner;
use crate::stream::{Line, stream};

/// Runs `command` in the running container `id` through
/// [`argv::container_exec`], passing every line it writes to stdout or
/// stderr to `sink` as it comes, and returns its exit code: the command's
/// own, or Docker's 125 to 127 when Docker could not run it (no such
/// container, not running, no such program).
///
/// A non-zero exit whose stderr says the Engine did not answer is
/// [`DockerError::Unreachable`]; a run past `timeout` is
/// [`DockerError::Timeout`], with the `docker` client killed (the process
/// in the container is not Docker's client's to stop and may still run).
pub async fn exec<S: AsRef<str>>(
    runner: &Runner,
    id: &str,
    command: &[S],
    timeout: Duration,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<i32, DockerError> {
    let argv = argv::container_exec(id, command)?;
    let done = stream(runner, argv.args(), Some(timeout), sink)
        .await
        .map_err(DockerError::from_run)?;
    if done.status.success() {
        return Ok(0);
    }
    match DockerError::from_exit(argv.command(), done.status, &done.stderr_tail) {
        e @ DockerError::Unreachable(_) => Err(e),
        e => done.status.code().ok_or(e),
    }
}
