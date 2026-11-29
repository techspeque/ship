//! `ship exec` (feat-0002): one command run in a running container of a
//! service, as an `exec` operation on the environment's lock (ADR-0011),
//! with one audit event.
//!
//! `POST /api/v1/projects/{project}/exec` with `env` and `service` in the
//! query ([`ship_core::api::exec_path`]) and an [`ExecRequest`] body.
//! Refused before any operation: a malformed body or command (`400`), an
//! unknown project, environment or service (`404`), no `service` when the
//! environment has several (`400`, naming them) or none (`409`). Everything
//! else is decided inside the operation, on the environment as it is when
//! the operation runs:
//!
//! - a removed or stopped environment, or a service desired stopped, fails
//!   `conflict` and runs nothing;
//! - the service's containers are found by Ship's labels and the first
//!   running one, by name, is used; none running fails `conflict`;
//! - the operation's `exec` record is stored, the audit event appended, and
//!   phase `deploying` entered naming the command, the service and the
//!   container;
//! - the command runs through `container exec` ([`ship_docker::exec`]): no
//!   TTY, no stdin, its words never read by Docker as flags. Each line it
//!   writes, stdout and stderr in the order they come, is one line of the
//!   operation's log and one `log` event, redacted as every operation's;
//! - its exit code is stored. 0 succeeds; any other fails `command_failed`
//!   `the command exited N`. Past the host's build timeout Ship stops
//!   waiting and fails `command_failed`; the process in the container is
//!   not Ship's to stop and may still run. Docker unreachable is
//!   `docker_unavailable`.
//!
//! The audit event's detail names the environment, the service and the
//! command, redacted by the queue's [`crate::log::Redactor`] before it is
//! stored. `GET /api/v1/operations/{id}/exec` answers the [`ExecView`].

use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::json;
use ship_core::api::{EXEC_KIND, ExecRequest, ExecView, NamedRef, ProjectRef, check_exec_command};
use ship_core::{
    ApiError, ContainerState, DesiredState, EnvironmentId, ErrorCode, Observation, OperationId,
    OperationPhase, ServiceId,
};
use ship_docker::{ContainerObservation, DockerError, Selector};
use ship_store::{NewAuditEvent, Store, StoreError};

use crate::deploy::{Deployer, LogForward, docker_failure};
use crate::http::{accept, error_response};
use crate::queue::{Context, JobFailure, Queue};
use crate::settings::OPERATOR;

/// What the exec handler needs from the daemon.
pub struct ExecContext<'a> {
    pub store: &'a Store,
    pub queue: &'a Queue,
    pub deployer: &'a std::sync::Arc<Deployer>,
}

/// The exec handler. See the module documentation.
pub async fn handle(
    cx: ExecContext<'_>,
    project: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &Bytes,
) -> Response {
    let (env, service) = match crate::config::parse_query(query) {
        Ok(parsed) => parsed,
        Err(e) => return error_response(e),
    };
    let request: ExecRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => {
            // Value-free: serde's message quotes the input, which may hold a
            // secret value (f-066). Only where the body went wrong is told.
            return error_response(ApiError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "the request body is not a valid exec request (line {}, column {}); \
                     expected {{\"command\": [\"WORD\", ...]}}",
                    e.line(),
                    e.column()
                ),
            ));
        }
    };
    if let Some(why) = check_exec_command(&request.command) {
        return error_response(ApiError::new(ErrorCode::InvalidRequest, why));
    }
    let env = env.unwrap_or_else(|| ship_store::DEVELOPMENT.to_owned());
    let scope =
        match crate::config::find_scope(cx.store, project, Some(&env), service.as_deref()).await {
            Ok(scope) => scope,
            Err(e) => return error_response(e),
        };
    let Some(environment) = scope.environment else {
        return error_response(ApiError::new(ErrorCode::Internal, "no environment"));
    };
    let service = match scope.service {
        Some(s) => s,
        None => match only_service(cx.store, environment.id).await {
            Ok(s) => s,
            Err(e) => return error_response(e),
        },
    };
    // Redacted here, once, so the stored detail never holds a secret value.
    let detail = json!({
        "environment": environment.name.as_str(),
        "service": service.name.as_str(),
        "command": request.command,
    })
    .to_string();
    let detail =
        String::from_utf8_lossy(&cx.queue.redactor().redact(detail.as_bytes())).into_owned();
    let target = Target {
        environment: environment.id,
        service: service.id,
        command: request.command,
        detail,
    };
    let deployer = std::sync::Arc::clone(cx.deployer);
    let job = move |ctx: Context| async move { run(&ctx, &deployer, &target).await };
    accept(cx.queue, headers, EXEC_KIND, Some(environment.id), job).await
}

/// The environment's only service, when `ship exec` names none.
async fn only_service(
    store: &Store,
    environment: EnvironmentId,
) -> Result<ship_store::Service, ApiError> {
    let mut services = store.list_services(environment).await.map_err(|e| {
        tracing::error!(error = %e, "reading the database failed");
        ApiError::new(
            ErrorCode::Internal,
            "the daemon could not read its database",
        )
    })?;
    match services.len() {
        0 => Err(ApiError::new(
            ErrorCode::Conflict,
            "nothing is deployed in this environment yet; push it first",
        )),
        1 => Ok(services.remove(0)),
        _ => Err(ApiError::new(
            ErrorCode::InvalidRequest,
            format!(
                "the environment has several services ({}); name one as PROJECT/SERVICE",
                services
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// What to run where, by id; the environment and service are read again
/// when it runs.
#[derive(Debug, Clone)]
struct Target {
    environment: EnvironmentId,
    service: ServiceId,
    command: Vec<String>,
    /// The audit event's detail, already redacted.
    detail: String,
}

fn conflict(message: impl Into<String>) -> JobFailure {
    JobFailure::new(ErrorCode::Conflict, message)
}

/// Runs the command inside its operation.
async fn run(ctx: &Context, d: &Deployer, target: &Target) -> Result<(), JobFailure> {
    let store = d.store();
    let env = store.get_environment(target.environment).await?;
    let service = match store.get_service(target.service).await {
        Ok(s) => s,
        Err(StoreError::NotFound { .. }) => {
            return Err(conflict("the service no longer exists in this environment"));
        }
        Err(e) => return Err(e.into()),
    };
    match env.desired_state {
        DesiredState::Removed => {
            return Err(conflict(
                "the environment was removed, so nothing runs in it; bring it back with \
                 `ship push --recreate`",
            ));
        }
        DesiredState::Stopped => {
            return Err(conflict(
                "the environment is stopped; start it with `ship start`",
            ));
        }
        DesiredState::Running => {}
    }
    if service.desired_state == DesiredState::Stopped {
        return Err(conflict(format!(
            "{} is stopped; start it with `ship start PROJECT/{}`",
            service.name, service.name
        )));
    }
    let selector = Selector::environment(env.id).service(service.id);
    let containers = ship_docker::containers(d.docker(), &selector)
        .await
        .map_err(|e| {
            docker_failure(
                e,
                ErrorCode::CommandFailed,
                &format!("finding the containers of {}", service.name),
            )
        })?;
    let Some(container) = first_running(containers) else {
        return Err(conflict(format!(
            "{} has no running container; `ship status` shows its state",
            service.name
        )));
    };
    store.record_exec(ctx.operation_id(), service.id).await?;
    store
        .append_audit_event(&NewAuditEvent {
            actor: OPERATOR,
            action: EXEC_KIND,
            target: &service.id.to_string(),
            detail: Some(&target.detail),
        })
        .await?;
    ctx.enter(
        OperationPhase::Deploying,
        &format!(
            "running `{}` in {} (container {})",
            target.command.join(" "),
            service.name,
            container.name
        ),
    )
    .await?;
    let forward = LogForward::start(ctx);
    let result = {
        let mut sink = forward.sink();
        ship_docker::exec::exec(
            d.docker(),
            &container.id,
            &target.command,
            d.build_timeout(),
            &mut sink,
        )
        .await
    };
    forward.finish().await?;
    match result {
        Ok(code) => {
            store.set_exec_exit_code(ctx.operation_id(), code).await?;
            if code == 0 {
                Ok(())
            } else {
                Err(JobFailure::new(
                    ErrorCode::CommandFailed,
                    format!("the command exited {code}"),
                ))
            }
        }
        Err(DockerError::Timeout(after)) => Err(JobFailure::new(
            ErrorCode::CommandFailed,
            format!(
                "the command ran longer than {} s, the host's build timeout; Ship stopped \
                 waiting, and it may still be running in the container",
                after.as_secs()
            ),
        )),
        Err(e) => Err(docker_failure(
            e,
            ErrorCode::CommandFailed,
            "running the command",
        )),
    }
}

/// The first running container, by name.
fn first_running(mut containers: Vec<ContainerObservation>) -> Option<ContainerObservation> {
    containers.retain(|c| {
        matches!(
            c.observation,
            Observation::Reachable {
                container: ContainerState::Running,
                ..
            }
        )
    });
    containers.sort_by(|a, b| a.name.cmp(&b.name));
    containers.into_iter().next()
}

/// The [`ExecView`] of `operation`, or `None` when it ran no command.
pub async fn view(store: &Store, operation: OperationId) -> Result<Option<ExecView>, StoreError> {
    let Some(record) = store.get_exec(operation).await? else {
        return Ok(None);
    };
    let service = store.get_service(record.service_id).await?;
    let env = store.get_environment(service.environment_id).await?;
    let project = store.get_project(env.project_id).await?;
    Ok(Some(ExecView {
        operation_id: record.operation_id,
        project: ProjectRef {
            id: project.id,
            slug: project.slug,
        },
        environment: NamedRef {
            id: env.id,
            name: env.name.to_string(),
        },
        service: NamedRef {
            id: service.id,
            name: service.name,
        },
        exit_code: record.exit_code,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ship_core::{HealthCheck, ProjectId, ReleaseId};
    use ship_docker::ShipLabels;

    fn container(name: &str, state: ContainerState) -> ContainerObservation {
        ContainerObservation {
            id: "a".repeat(64),
            name: name.to_owned(),
            compose_service: Some("web".to_owned()),
            labels: ShipLabels {
                project: ProjectId::from_parts(1, 1).unwrap(),
                environment: EnvironmentId::from_parts(1, 1).unwrap(),
                service: Some(ServiceId::from_parts(1, 1).unwrap()),
                release: ReleaseId::from_parts(1, 1).unwrap(),
            },
            observation: Observation::Reachable {
                container: state,
                health: HealthCheck::None,
                oom_killed: false,
            },
            restart_count: 0,
            started_at: None,
        }
    }

    #[test]
    fn the_first_running_container_by_name_is_used() {
        let got = first_running(vec![
            container("web-3", ContainerState::Running),
            container("web-1", ContainerState::Exited { exit_code: 0 }),
            container("web-2", ContainerState::Running),
        ]);
        assert_eq!(got.unwrap().name, "web-2");
        assert!(first_running(vec![container("web-1", ContainerState::Paused)]).is_none());
        assert!(first_running(Vec::new()).is_none());
    }
}
