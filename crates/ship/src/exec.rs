//! `ship exec PROJECT[/SERVICE] -- COMMAND [ARG...]` (feat-0002): one
//! command run in a running container of a service, through the target's
//! daemon, as an `exec` operation followed to its end.
//!
//! No TTY and no stdin. Text output: the command's lines on stdout as they
//! come (its stdout and stderr merged, in the order received), Ship's own
//! lines on stderr. `-o json`: event lines and one last result line
//! (`exec-*.jsonl`). The exit status is the command's own when it ran to an
//! exit; otherwise as `after_help` says.

use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Duration;

use serde::Serialize;
use ship_core::api::{
    ExecRequest, ExecView, IDEMPOTENCY_KEY_HEADER, OperationEventView, OperationView,
    check_exec_command, config_query, exec_path, operation_exec_path, operation_path,
};
use ship_core::{
    EnvironmentId, OperationId, OperationPhase, OperationStatus, ProjectId, ServiceId, Slug,
};

use crate::client::{self, ClientError, Endpoint};
use crate::commands::{Output, ToArgs, USAGE, endpoint, fail, runtime};
use crate::exit;
use crate::follow::{self, Halt};

/// How long a lost daemon is waited for while following.
const RECONNECT: Duration = Duration::from_secs(60);

#[derive(Debug, clap::Args)]
#[command(
    after_help = "Exit status: the command's own exit code when it ran to an exit. \
                        When it did not: 1 refused or failed before it ran (unknown project \
                        or service, environment removed or stopped, service stopped or not \
                        running, several services and no /SERVICE) or ran past the host's \
                        build timeout; 2 usage; 90 no daemon answered; 91 incompatible \
                        daemon; 92 Docker is unavailable on the host; 93 the daemon stopped \
                        during it; 94 the connection was lost while waiting (the command \
                        continues); 99 internal. A command may itself exit 1 or 90-99: \
                        `-o json` has `exit_code`, null when it did not run to an exit."
)]
pub struct ExecArgs {
    /// PROJECT, or PROJECT/SERVICE. PROJECT alone is the only service of a
    /// project that has one.
    #[arg(value_name = "PROJECT[/SERVICE]")]
    target: String,
    /// The environment [default: development].
    #[arg(long, value_name = "E")]
    env: Option<String>,
    /// `json`: event lines and a last result line, instead of the output.
    #[arg(short = 'o', long = "output", value_enum, default_value_t)]
    output: Output,
    /// Give up sending the request after this many seconds, including the
    /// ssh connection. The command itself may run up to the host's build
    /// timeout.
    #[arg(long, value_name = "SECS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=3600))]
    timeout: u64,
    #[command(flatten)]
    to: ToArgs,
    /// The command and its arguments, after `--`. Passed to the command as
    /// they are: never to Docker, never through a shell.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    command: Vec<String>,
}

pub fn exec(args: ExecArgs) -> ExitCode {
    let (slug, service) = match crate::lifecycle::parse_target(&args.target) {
        Ok(parsed) => parsed,
        Err(why) => return fail(why, USAGE),
    };
    if let Some(why) = check_exec_command(&args.command) {
        return fail(why, USAGE);
    }
    let endpoint = match endpoint(&args.to) {
        Ok(e) => e,
        Err(code) => return code,
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    let request = Request {
        slug,
        service,
        env: args.env,
        command: args.command,
        output: args.output,
        timeout: Duration::from_secs(args.timeout),
    };
    let code = rt.block_on(run(&endpoint, &request));
    drop(rt);
    ExitCode::from(code)
}

struct Request {
    slug: Slug,
    service: Option<String>,
    env: Option<String>,
    command: Vec<String>,
    output: Output,
    timeout: Duration,
}

impl Request {
    fn env_name(&self) -> &str {
        self.env.as_deref().unwrap_or("development")
    }
}

/// The last line of `ship exec -o json` (`exec-*.jsonl`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ResultLine {
    #[serde(rename = "type")]
    kind: &'static str,
    operation_id: Option<OperationId>,
    /// An operation status, or `unknown` after the connection was lost.
    status: String,
    failure: Option<FailureLine>,
    project: ProjectLine,
    environment: EnvironmentLine,
    service: ServiceLine,
    /// The command's exit code; `null` when it did not run to an exit.
    exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FailureLine {
    /// The operation's failure code, or the exit code's name for a failure
    /// of the client.
    code: String,
    phase: Option<OperationPhase>,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ProjectLine {
    id: Option<ProjectId>,
    slug: Slug,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EnvironmentLine {
    id: Option<EnvironmentId>,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ServiceLine {
    id: Option<ServiceId>,
    name: Option<String>,
}

impl ResultLine {
    /// What the client knows before the daemon says more.
    fn of(request: &Request) -> ResultLine {
        ResultLine {
            kind: "result",
            operation_id: None,
            status: "failed".to_owned(),
            failure: None,
            project: ProjectLine {
                id: None,
                slug: request.slug.clone(),
            },
            environment: EnvironmentLine {
                id: None,
                name: request.env_name().to_owned(),
            },
            service: ServiceLine {
                id: None,
                name: request.service.clone(),
            },
            exit_code: None,
        }
    }

    /// Filled from the operation as it ended and what it ran in.
    fn ended(mut self, view: &OperationView, exec: Option<&ExecView>) -> ResultLine {
        self.operation_id = Some(view.id);
        self.status = view.status.to_string();
        self.failure = view.failure.as_ref().map(|f| FailureLine {
            code: f.code.to_string(),
            phase: Some(f.phase),
            message: f.message.clone(),
        });
        if let Some(e) = exec {
            self.project.id = Some(e.project.id);
            self.environment = EnvironmentLine {
                id: Some(e.environment.id),
                name: e.environment.name.clone(),
            };
            self.service = ServiceLine {
                id: Some(e.service.id),
                name: Some(e.service.name.clone()),
            };
            self.exit_code = e.exit_code;
        } else {
            self.environment.id = view.environment_id;
        }
        self
    }

    /// A failure of the client, named by its exit code.
    fn client_failure(mut self, op: Option<OperationId>, code: u8, message: String) -> ResultLine {
        self.operation_id = op;
        self.status = if code == exit::CONNECTION_LOST {
            "unknown".to_owned()
        } else {
            "failed".to_owned()
        };
        self.failure = Some(FailureLine {
            code: exit::name(code).to_owned(),
            phase: None,
            message,
        });
        self
    }
}

async fn run(endpoint: &Endpoint, request: &Request) -> u8 {
    let path = format!(
        "{}{}",
        exec_path(&request.slug),
        config_query(request.env.as_deref(), request.service.as_deref())
    );
    let body = serde_json::to_vec(&ExecRequest {
        command: request.command.clone(),
    })
    .expect("a request serialises");
    let key = new_key();
    let headers = [(IDEMPOTENCY_KEY_HEADER, key.as_str())];
    let submitted: OperationView =
        match client::post_json(endpoint, &path, &headers, body, request.timeout).await {
            Ok(view) => view,
            Err(e) => return client_failure(request, None, &e),
        };
    let op = submitted.id;
    let output = request.output;
    let followed = follow::follow(endpoint, op, 0, RECONNECT, |e| {
        print!("{}", render_event(e, output));
        let _ = io::stdout().flush();
    })
    .await;
    if let Err(halt) = followed {
        return halted(request, op, halt);
    }
    let view = match ended(endpoint, op).await {
        Ok(view) => view,
        Err(halt) => return halted(request, op, halt),
    };
    let exec: Option<ExecView> =
        match follow::get_retrying(endpoint, &operation_exec_path(op), RECONNECT).await {
            Ok(exec) => exec,
            Err(halt) => return halted(request, op, halt),
        };
    let code = exit_code(&view, exec.as_ref().and_then(|e| e.exit_code));
    let line = ResultLine::of(request).ended(&view, exec.as_ref());
    print_result(request, &line);
    code
}

/// One event as printed. Text: the command's lines on stdout as they are,
/// Ship's own on stderr (returned empty here, printed there). JSON: an
/// event line; the terminal event is left out, the result follows.
fn render_event(e: &OperationEventView, output: Output) -> String {
    if e.event == "finished" {
        return String::new();
    }
    match output {
        Output::Json => crate::push::render_event(e, Output::Json),
        Output::Text if e.event == "log" => format!("{}\n", e.message),
        Output::Text => {
            eprintln!("ship exec: {}", e.message);
            String::new()
        }
    }
}

fn print_result(request: &Request, line: &ResultLine) {
    match request.output {
        Output::Json => println!(
            "{}",
            serde_json::to_string(line).expect("a result serialises")
        ),
        Output::Text => eprint!("{}", render_result_text(line)),
    }
}

/// The text end, all on stderr: nothing after a success, else the failure
/// and the operation.
fn render_result_text(line: &ResultLine) -> String {
    if line.status == OperationStatus::Succeeded.to_string() {
        return String::new();
    }
    let mut err = match &line.failure {
        Some(f) => {
            let phase = f.phase.map(|p| format!(" in {p}")).unwrap_or_default();
            format!(
                "ship exec: {} ({}{phase}): {}\n",
                line.status, f.code, f.message
            )
        }
        None => format!("ship exec: {}\n", line.status),
    };
    if let Some(op) = line.operation_id {
        err.push_str(&format!("Operation: {op}\n"));
    }
    err
}

/// The command's exit code when it ran to an exit. Otherwise 0 for a
/// success; Docker unavailable and an interruption keep their reserved
/// codes; every other failure, a refusal included, is 1.
fn exit_code(view: &OperationView, command: Option<i32>) -> u8 {
    if let Some(code) = command {
        return u8::try_from(code).unwrap_or(exit::FAILED);
    }
    match (view.status, &view.failure) {
        (OperationStatus::Succeeded, _) => exit::SUCCEEDED,
        (OperationStatus::Interrupted, _) => exit::INTERRUPTED,
        (_, Some(f)) => match exit::for_failure(&f.code) {
            code @ (exit::DOCKER_UNAVAILABLE | exit::INTERRUPTED) => code,
            _ => exit::FAILED,
        },
        (_, None) => exit::FAILED,
    }
}

/// The operation once its status is terminal: the daemon stores the
/// terminal event before the terminal phase, so it is read until it ended.
async fn ended(endpoint: &Endpoint, op: OperationId) -> Result<OperationView, Halt> {
    let deadline = std::time::Instant::now() + follow::REQUEST_TIMEOUT;
    loop {
        let view: OperationView = follow::get_retrying(endpoint, &operation_path(op), RECONNECT)
            .await?
            .ok_or_else(|| {
                Halt::Client(ClientError::BadResponse(
                    "the operation vanished".to_owned(),
                ))
            })?;
        let terminal = matches!(
            view.status,
            OperationStatus::Succeeded | OperationStatus::Failed | OperationStatus::Interrupted
        );
        if terminal || std::time::Instant::now() >= deadline {
            return Ok(view);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A failure of the request itself: `400` and `404` refusals are 1.
fn client_failure(request: &Request, op: Option<OperationId>, e: &ClientError) -> u8 {
    let code = match exit::for_client_error(e) {
        exit::INTERNAL if matches!(e, ClientError::Api(_)) => exit::FAILED,
        code => code,
    };
    let line = ResultLine::of(request).client_failure(op, code, e.to_string());
    match request.output {
        Output::Json => print_result(request, &line),
        Output::Text => eprintln!("ship exec: {e}"),
    }
    code
}

fn halted(request: &Request, op: OperationId, halt: Halt) -> u8 {
    match halt {
        Halt::Client(e) => client_failure(request, Some(op), &e),
        Halt::Lost(why) => {
            let message = format!(
                "lost the daemon while waiting ({why}); operation {op} continues on the host"
            );
            let line = ResultLine::of(request).client_failure(
                Some(op),
                exit::CONNECTION_LOST,
                message.clone(),
            );
            match request.output {
                Output::Json => print_result(request, &line),
                Output::Text => eprintln!("ship exec: {message}"),
            }
            exit::CONNECTION_LOST
        }
    }
}

/// A key no other request of this client uses: the process id and time.
fn new_key() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("exec-{}-{nanos}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use ship_core::api::{NamedRef, OperationFailureView, ProjectRef};
    use ship_core::{ReceivedCode, Timestamp};

    const SUCCEEDED_FIXTURE: &str = include_str!("../tests/fixtures/exec-succeeded.jsonl");
    const FAILED_FIXTURE: &str = include_str!("../tests/fixtures/exec-failed.jsonl");

    fn request() -> Request {
        Request {
            slug: Slug::parse("my-app").unwrap(),
            service: Some("web".to_owned()),
            env: None,
            command: vec!["./manage.py".to_owned(), "migrate".to_owned()],
            output: Output::Json,
            timeout: Duration::from_secs(30),
        }
    }

    fn view(op: &str, status: OperationStatus, failure: Option<(&str, &str)>) -> OperationView {
        let at = Timestamp::from_unix_millis(0).unwrap();
        OperationView {
            id: op.parse().unwrap(),
            kind: "exec".to_owned(),
            environment_id: Some("env_01aryz6s41tsv4rrffq69g5fav".parse().unwrap()),
            phase: OperationPhase::Deploying,
            status,
            failure: failure.map(|(code, message)| OperationFailureView {
                code: ReceivedCode::from(code.to_owned()),
                phase: OperationPhase::Deploying,
                message: message.to_owned(),
            }),
            log_bytes: 0,
            created_at: at,
            updated_at: at,
        }
    }

    fn exec_view(op: &str, exit_code: Option<i32>) -> ExecView {
        ExecView {
            operation_id: op.parse().unwrap(),
            project: ProjectRef {
                id: "prj_01aryz6s41tsv4rrffq69g5fav".parse().unwrap(),
                slug: Slug::parse("my-app").unwrap(),
            },
            environment: NamedRef {
                id: "env_01aryz6s41tsv4rrffq69g5fav".parse().unwrap(),
                name: "development".to_owned(),
            },
            service: NamedRef {
                id: "svc_01aryz6s41tsv4rrffq69g5fav".parse().unwrap(),
                name: "web".to_owned(),
            },
            exit_code,
        }
    }

    const OK_OP: &str = "op_01aryz6s41tsv4rrffq69g5fav";
    const FAILED_OP: &str = "op_01aryz6s41tsv4rrffq69g5faw";

    /// Every event line of both fixtures prints back byte for byte.
    #[test]
    fn event_lines_are_the_fixtures() {
        for fixture in [SUCCEEDED_FIXTURE, FAILED_FIXTURE] {
            for line in fixture.lines() {
                let v: Value = serde_json::from_str(line).unwrap();
                if v["type"] != "event" {
                    continue;
                }
                let e: OperationEventView = serde_json::from_value(v).unwrap();
                assert_eq!(render_event(&e, Output::Json), format!("{line}\n"));
            }
        }
    }

    /// The result lines print back byte for byte.
    #[test]
    fn result_lines_are_the_fixtures() {
        let ok = ResultLine::of(&request()).ended(
            &view(OK_OP, OperationStatus::Succeeded, None),
            Some(&exec_view(OK_OP, Some(0))),
        );
        assert_eq!(
            serde_json::to_string(&ok).unwrap(),
            SUCCEEDED_FIXTURE.lines().last().unwrap()
        );
        let failed = ResultLine::of(&request()).ended(
            &view(
                FAILED_OP,
                OperationStatus::Failed,
                Some(("command_failed", "the command exited 3")),
            ),
            Some(&exec_view(FAILED_OP, Some(3))),
        );
        assert_eq!(
            serde_json::to_string(&failed).unwrap(),
            FAILED_FIXTURE.lines().last().unwrap()
        );
    }

    #[test]
    fn a_refusal_before_the_command_ran_keeps_every_field() {
        let line = ResultLine::of(&request()).ended(
            &view(
                OK_OP,
                OperationStatus::Failed,
                Some(("conflict", "the environment is stopped")),
            ),
            None,
        );
        let v = serde_json::to_value(&line).unwrap();
        assert_eq!(v["exit_code"], Value::Null);
        assert_eq!(
            v["service"],
            serde_json::json!({ "id": null, "name": "web" })
        );
        assert_eq!(v["project"]["id"], Value::Null);
        assert_eq!(v["environment"]["id"], "env_01aryz6s41tsv4rrffq69g5fav");
        let fixture: Value =
            serde_json::from_str(SUCCEEDED_FIXTURE.lines().last().unwrap()).unwrap();
        let keys = |v: &Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(keys(&v), keys(&fixture));

        let lost = ResultLine::of(&request()).client_failure(
            Some(OK_OP.parse().unwrap()),
            exit::CONNECTION_LOST,
            "lost".to_owned(),
        );
        assert_eq!(lost.status, "unknown");
        assert_eq!(lost.failure.unwrap().code, "connection_lost");
    }

    #[test]
    fn exit_codes() {
        let ok = view(OK_OP, OperationStatus::Succeeded, None);
        assert_eq!(exit_code(&ok, Some(0)), 0);
        assert_eq!(exit_code(&ok, None), 0);
        let failed = view(
            OK_OP,
            OperationStatus::Failed,
            Some(("command_failed", "the command exited 3")),
        );
        // The command's own code, whatever it is.
        for code in [1, 3, 92, 127, 255] {
            assert_eq!(exit_code(&failed, Some(code)), code as u8);
        }
        // It did not run to an exit.
        for (code, want) in [
            ("conflict", exit::FAILED),
            ("not_found", exit::FAILED),
            ("command_failed", exit::FAILED),
            ("something_new", exit::FAILED),
            ("docker_unavailable", exit::DOCKER_UNAVAILABLE),
        ] {
            let v = view(OK_OP, OperationStatus::Failed, Some((code, "x")));
            assert_eq!(exit_code(&v, None), want, "{code}");
        }
        let interrupted = view(
            OK_OP,
            OperationStatus::Interrupted,
            Some(("interrupted", "x")),
        );
        assert_eq!(exit_code(&interrupted, None), exit::INTERRUPTED);
    }

    #[test]
    fn text_puts_the_command_on_stdout_and_ship_on_stderr() {
        let e = OperationEventView {
            operation_id: OK_OP.parse().unwrap(),
            sequence: 2,
            phase: OperationPhase::Deploying,
            event: "log".to_owned(),
            message: "  indented output".to_owned(),
            ts: Timestamp::from_unix_millis(0).unwrap(),
        };
        assert_eq!(render_event(&e, Output::Text), "  indented output\n");
        let started = OperationEventView {
            event: "phase_started".to_owned(),
            ..e.clone()
        };
        assert_eq!(render_event(&started, Output::Text), "");
        let end = OperationEventView {
            event: "finished".to_owned(),
            ..e
        };
        assert_eq!(render_event(&end, Output::Text), "");
        assert_eq!(render_event(&end, Output::Json), "");

        let ok = ResultLine::of(&request()).ended(
            &view(OK_OP, OperationStatus::Succeeded, None),
            Some(&exec_view(OK_OP, Some(0))),
        );
        assert_eq!(render_result_text(&ok), "");
        let failed = ResultLine::of(&request()).ended(
            &view(
                FAILED_OP,
                OperationStatus::Failed,
                Some(("command_failed", "the command exited 3")),
            ),
            Some(&exec_view(FAILED_OP, Some(3))),
        );
        assert_eq!(
            render_result_text(&failed),
            format!(
                "ship exec: failed (command_failed in deploying): the command exited 3\n\
                 Operation: {FAILED_OP}\n"
            )
        );
    }
}
