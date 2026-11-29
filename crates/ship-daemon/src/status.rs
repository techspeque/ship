//! `ship status`, `ship deployments` and `ship projects` as the API serves
//! them (ADR-0006): desired state from the store, the last deployment from
//! the history, and what Docker reports now, kept apart.

use std::path::Path;

use ship_core::api::{
    DeploymentFailureView, DeploymentList, DeploymentView, EndpointView, EnvironmentView,
    InterruptionView, LastDeploymentView, ProjectRef, RECOVER_KIND, RecoveryView,
    ServiceStatusView, StatusView,
};
use ship_core::{
    ApiError, DeploymentAction, DeploymentResult, DesiredState, EnvironmentSummary, ErrorCode,
    OperationPhase, ProjectList, ProjectSummary, ReceivedCode, RouteStatus, ServiceStatus,
};
use ship_docker::Runner;
use ship_store::{Deployment, Environment, Operation, Project, Store, StoreError};

use crate::observe::observe;

/// The deployment `ship status` reports: the latest that succeeded, which
/// is the one serving, so a later failure leaves it visible; else the
/// latest of any result; `None` when there is none. `deployments` is
/// newest first.
pub fn reported(deployments: &[Deployment]) -> Option<&Deployment> {
    deployments
        .iter()
        .find(|d| d.result == Some(DeploymentResult::Succeeded))
        .or_else(|| deployments.first())
}

/// The deployments `ship status` may report as interrupted part-way,
/// newest first: those interrupted with nothing succeeding after them (a
/// success, a removal included, settles what Docker runs). Which of them
/// counts depends on its operation's phase ([`part_way`]).
pub fn interruption_candidates(deployments: &[Deployment]) -> impl Iterator<Item = &Deployment> {
    deployments
        .iter()
        .take_while(|d| d.result != Some(DeploymentResult::Succeeded))
        .filter(|d| {
            d.result == Some(DeploymentResult::Interrupted) && d.action == DeploymentAction::Deploy
        })
}

/// Whether an operation interrupted in `phase` may have changed what Docker
/// runs: in `deploying` and `verifying` the new containers have started to
/// replace the old in place; before that nothing in Docker changed (Human,
/// 2026-11-28).
pub fn part_way(phase: OperationPhase) -> bool {
    matches!(phase, OperationPhase::Deploying | OperationPhase::Verifying)
}

/// The command that puts an interrupted environment right: `ship redeploy`
/// of the release that served before it, when there is one; `ship push
/// --recreate` for an environment still removed; else `ship push`, since
/// there is nothing to redeploy. `--env` is added outside `development`.
pub fn recovery_command(
    project: &Project,
    environment: &Environment,
    deployments: &[Deployment],
) -> String {
    let env = if environment.name.as_str() == ship_store::DEVELOPMENT {
        String::new()
    } else {
        format!(" --env {}", environment.name.as_str())
    };
    let serving = deployments
        .iter()
        .find(|d| d.result == Some(DeploymentResult::Succeeded))
        .filter(|d| d.action == DeploymentAction::Deploy);
    if environment.desired_state == DesiredState::Removed {
        format!("ship push --project {}{env} --recreate", project.slug)
    } else if serving.is_some() {
        format!("ship redeploy {}{env}", project.slug)
    } else {
        format!("ship push --project {}{env}", project.slug)
    }
}

/// The interruption `ship status` reports for `environment`, if any.
pub async fn interruption(
    store: &Store,
    project: &Project,
    environment: &Environment,
    deployments: &[Deployment],
) -> Result<Option<InterruptionView>, StoreError> {
    for d in interruption_candidates(deployments) {
        let op = store.get_operation(d.operation_id).await?;
        if let Some(phase) = op.failure_phase.filter(|p| part_way(*p)) {
            return Ok(Some(InterruptionView {
                deployment_id: d.id,
                operation_id: d.operation_id,
                release_id: d.release_id,
                phase: phase.as_str().to_owned(),
                command: recovery_command(project, environment, deployments),
            }));
        }
    }
    Ok(None)
}

/// The command that restarts `environment` of `project` in dependency
/// order: `ship restart PROJECT`, with `--env` outside `development`.
pub fn restart_command(project: &Project, environment: &Environment) -> String {
    if environment.name.as_str() == ship_store::DEVELOPMENT {
        format!("ship restart {}", project.slug)
    } else {
        format!(
            "ship restart {} --env {}",
            project.slug,
            environment.name.as_str()
        )
    }
}

/// The daemon's restart after a boot that gave up, if `operations` (the
/// environment's, newest first) end with one: the newest that ended is a
/// failed `recover` ([`crate::boot`]). Any later operation that ended
/// settles it.
pub fn recovery(
    project: &Project,
    environment: &Environment,
    operations: &[Operation],
) -> Option<RecoveryView> {
    let latest = operations.iter().find(|o| o.phase.is_terminal())?;
    if latest.kind != RECOVER_KIND || latest.phase != OperationPhase::Failed {
        return None;
    }
    Some(RecoveryView {
        operation_id: latest.id,
        message: latest.failure_message.clone().unwrap_or_default(),
        command: restart_command(project, environment),
    })
}

/// The status of `environment` of `project`: its services observed now
/// (and recorded), each with the endpoints of its confirmed routes that
/// answer now and whether its config is stale.
pub async fn status_view(
    store: &Store,
    docker: &Runner,
    state_dir: &Path,
    project: &Project,
    environment: &Environment,
) -> Result<StatusView, StoreError> {
    let deployments = store.list_deployments(environment.id).await?;
    let last_deployment = reported(&deployments).map(|d| LastDeploymentView {
        id: d.id,
        action: d.action.as_str().to_owned(),
        release_id: d.release_id,
        operation_id: d.operation_id,
        result: d.result.map(|r| r.as_str().to_owned()),
        started_at: d.started_at,
        ended_at: d.ended_at,
    });
    let interruption = interruption(store, project, environment, &deployments).await?;
    let recovery = recovery(
        project,
        environment,
        &store.list_operations(environment.id).await?,
    );
    let observed = observe(store, docker, environment).await?;
    let stale = crate::config::stale_services(store, state_dir, environment).await?;
    let routes = store.list_routes(environment.id).await?;
    let mut services = Vec::with_capacity(observed.len());
    for o in &observed {
        let (service, stored) = (&o.service, o.stored);
        let status = o.status(environment);
        let mut endpoints = Vec::new();
        // Only a confirmed route is ever shown (ADR-0010 rule 2), and only
        // while it answers (OVERVIEW §3.3); an unknown service shows none.
        if status != ServiceStatus::Unknown {
            for route in routes
                .iter()
                .filter(|r| r.service_id == service.id && r.status == RouteStatus::Confirmed)
            {
                if crate::push::answers(&route.address).await {
                    endpoints.push(EndpointView {
                        provider: route.provider.as_str().to_owned(),
                        address: route.address.clone(),
                    });
                }
            }
        }
        services.push(ServiceStatusView {
            id: service.id,
            name: service.name.clone(),
            kind: service.kind.as_str().to_owned(),
            desired_state: service.desired_state.as_str().to_owned(),
            status: status.as_str().to_owned(),
            restarts: stored.restarts,
            observed_at: stored.observed_at,
            stale_config: stale.contains(&service.name),
            endpoints,
        });
    }
    Ok(StatusView {
        project: ProjectRef {
            id: project.id,
            slug: project.slug.clone(),
        },
        environment: EnvironmentView {
            id: environment.id,
            name: environment.name.as_str().to_owned(),
            desired_state: environment.desired_state.as_str().to_owned(),
        },
        last_deployment,
        interruption,
        recovery,
        services,
    })
}

/// Every deployment of `environment`, newest first, each that did not
/// succeed with its operation's failure.
pub async fn deployment_list(
    store: &Store,
    environment: &Environment,
) -> Result<DeploymentList, StoreError> {
    let mut deployments = Vec::new();
    for d in store.list_deployments(environment.id).await? {
        let failure = match d.result {
            Some(DeploymentResult::Succeeded) => None,
            _ => {
                let op = store.get_operation(d.operation_id).await?;
                match (op.failure_code, op.failure_message, op.failure_phase) {
                    (Some(code), Some(message), Some(phase)) => Some(DeploymentFailureView {
                        code: ReceivedCode::from(code),
                        phase: phase.as_str().to_owned(),
                        message,
                    }),
                    _ => None,
                }
            }
        };
        deployments.push(DeploymentView {
            id: d.id,
            environment: environment.name.as_str().to_owned(),
            action: d.action.as_str().to_owned(),
            revision_id: d.revision_id,
            release_id: d.release_id,
            previous_release_id: d.previous_release_id,
            operation_id: d.operation_id,
            result: d.result.map(|r| r.as_str().to_owned()),
            failure,
            started_at: d.started_at,
            ended_at: d.ended_at,
        });
    }
    Ok(DeploymentList { deployments })
}

/// Every project with its environments, each with the overall status of
/// its services observed now (and recorded).
pub async fn project_list(store: &Store, docker: &Runner) -> Result<ProjectList, StoreError> {
    let mut projects = Vec::new();
    for p in store.list_projects().await? {
        let mut environments = Vec::new();
        for e in store.list_environments(p.id).await? {
            let observed = observe(store, docker, &e).await?;
            let status = ServiceStatus::overall(observed.iter().map(|o| o.status(&e)));
            environments.push(EnvironmentSummary {
                id: e.id,
                name: e.name.as_str().to_owned(),
                desired_state: e.desired_state.as_str().to_owned(),
                status: status.map(|s| s.as_str().to_owned()),
            });
        }
        projects.push(ProjectSummary {
            id: p.id,
            slug: p.slug,
            created_at: p.created_at,
            environments,
        });
    }
    Ok(ProjectList { projects })
}

/// `env` from a status or deployments query (`development` by default);
/// any other parameter is `400`.
pub fn env_of(query: Option<&str>) -> Result<String, ApiError> {
    let (env, service) = crate::config::parse_query(query)?;
    if service.is_some() {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "the query takes env only",
        ));
    }
    Ok(env.unwrap_or_else(|| ship_store::DEVELOPMENT.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ship_core::{
        DeploymentAction, DeploymentId, EnvironmentId, OperationId, RevisionId, Timestamp,
    };

    fn deployment(n: u128, result: Option<DeploymentResult>) -> Deployment {
        Deployment {
            id: DeploymentId::from_parts(1, n).unwrap(),
            environment_id: EnvironmentId::from_parts(1, 1).unwrap(),
            revision_id: RevisionId::from_parts(1, n).unwrap(),
            release_id: None,
            operation_id: OperationId::from_parts(1, n).unwrap(),
            result,
            previous_release_id: None,
            started_at: Timestamp::from_unix_millis(0).unwrap(),
            ended_at: None,
            action: DeploymentAction::Deploy,
            options: None,
        }
    }

    #[test]
    fn the_serving_deployment_is_reported() {
        use DeploymentResult::*;
        assert!(reported(&[]).is_none());
        // Newest first: a failure after a success leaves the success.
        let list = [
            deployment(3, Some(Failed)),
            deployment(2, Some(Succeeded)),
            deployment(1, Some(Succeeded)),
        ];
        assert_eq!(reported(&list).unwrap().id, list[1].id);
        // Nothing succeeded yet: the latest, whatever its result.
        let list = [deployment(2, None), deployment(1, Some(Failed))];
        assert_eq!(reported(&list).unwrap().id, list[0].id);
    }

    fn action(mut d: Deployment, action: DeploymentAction) -> Deployment {
        d.action = action;
        d
    }

    #[test]
    fn only_interruptions_after_the_last_success_are_candidates() {
        use DeploymentResult::*;
        let ids = |list: &[Deployment]| -> Vec<DeploymentId> {
            interruption_candidates(list).map(|d| d.id).collect()
        };
        assert!(ids(&[]).is_empty());
        let list = [
            deployment(4, Some(Failed)),
            deployment(3, Some(Interrupted)),
            deployment(2, Some(Interrupted)),
            deployment(1, Some(Succeeded)),
        ];
        assert_eq!(ids(&list), [list[1].id, list[2].id]);
        // A success after the interruption settles it.
        let list = [
            deployment(2, Some(Succeeded)),
            deployment(1, Some(Interrupted)),
        ];
        assert!(ids(&list).is_empty());
        // So does a removal.
        let list = [
            action(deployment(2, Some(Succeeded)), DeploymentAction::Remove),
            deployment(1, Some(Interrupted)),
        ];
        assert!(ids(&list).is_empty());
        // Still running: not interrupted.
        assert!(ids(&[deployment(1, None)]).is_empty());
    }

    #[test]
    fn only_deploying_and_verifying_are_part_way() {
        use OperationPhase::*;
        for phase in [Deploying, Verifying] {
            assert!(part_way(phase), "{phase}");
        }
        for phase in [
            Queued, Validating, Uploading, Building, Preparing, Succeeded,
        ] {
            assert!(!part_way(phase), "{phase}");
        }
    }

    #[test]
    fn the_recovery_command_names_what_works() {
        use DeploymentResult::*;
        let project = Project {
            id: ship_core::ProjectId::from_parts(1, 1).unwrap(),
            slug: ship_core::Slug::parse("app").unwrap(),
            created_at: Timestamp::from_unix_millis(0).unwrap(),
        };
        let env = |name: &str, desired| Environment {
            id: EnvironmentId::from_parts(1, 1).unwrap(),
            project_id: project.id,
            name: ship_core::Slug::parse(name).unwrap(),
            desired_state: desired,
            recovery_policy: ship_core::RecoveryPolicy::ObserveOnly,
            created_at: Timestamp::from_unix_millis(0).unwrap(),
        };
        let dev = env("development", DesiredState::Running);
        let served = [
            deployment(2, Some(Interrupted)),
            deployment(1, Some(Succeeded)),
        ];
        assert_eq!(
            recovery_command(&project, &dev, &served),
            "ship redeploy app"
        );
        assert_eq!(
            recovery_command(&project, &env("staging", DesiredState::Running), &served),
            "ship redeploy app --env staging"
        );
        // Nothing to redeploy: push again.
        let first = [deployment(1, Some(Interrupted))];
        assert_eq!(
            recovery_command(&project, &dev, &first),
            "ship push --project app"
        );
        // Interrupted while recreating a removed environment.
        let removed = [
            deployment(2, Some(Interrupted)),
            action(deployment(1, Some(Succeeded)), DeploymentAction::Remove),
        ];
        assert_eq!(
            recovery_command(
                &project,
                &env("development", DesiredState::Removed),
                &removed
            ),
            "ship push --project app --recreate"
        );
    }

    fn operation(n: u128, kind: &str, phase: OperationPhase) -> Operation {
        Operation {
            id: OperationId::from_parts(1, n).unwrap(),
            idempotency_key: format!("k{n}"),
            kind: kind.to_owned(),
            environment_id: Some(EnvironmentId::from_parts(1, 1).unwrap()),
            phase,
            status: ship_core::OperationStatus::Running,
            failure_code: None,
            failure_message: (phase == OperationPhase::Failed).then(|| "gave up".to_owned()),
            failure_phase: None,
            log_cursor: 0,
            created_at: Timestamp::from_unix_millis(0).unwrap(),
            updated_at: Timestamp::from_unix_millis(0).unwrap(),
        }
    }

    #[test]
    fn a_recover_that_gave_up_is_reported_until_another_operation_ends() {
        use OperationPhase::*;
        let project = Project {
            id: ship_core::ProjectId::from_parts(1, 1).unwrap(),
            slug: ship_core::Slug::parse("app").unwrap(),
            created_at: Timestamp::from_unix_millis(0).unwrap(),
        };
        let env = |name: &str| Environment {
            id: EnvironmentId::from_parts(1, 1).unwrap(),
            project_id: project.id,
            name: ship_core::Slug::parse(name).unwrap(),
            desired_state: DesiredState::Running,
            recovery_policy: ship_core::RecoveryPolicy::ObserveOnly,
            created_at: Timestamp::from_unix_millis(0).unwrap(),
        };
        let dev = env("development");
        assert_eq!(recovery(&project, &dev, &[]), None);
        // Newest first: a running operation does not settle it.
        let gave_up = [
            operation(3, "restart", Deploying),
            operation(2, RECOVER_KIND, Failed),
            operation(1, "push", Succeeded),
        ];
        let got = recovery(&project, &dev, &gave_up).unwrap();
        assert_eq!(got.operation_id, gave_up[1].id);
        assert_eq!(got.message, "gave up");
        assert_eq!(got.command, "ship restart app");
        let staging = recovery(&project, &env("staging"), &gave_up).unwrap();
        assert_eq!(staging.command, "ship restart app --env staging");
        // One that ended after it settles it, whatever its result.
        let settled = [
            operation(3, "restart", Failed),
            operation(2, RECOVER_KIND, Failed),
        ];
        assert_eq!(recovery(&project, &dev, &settled), None);
        // A recover that worked is not reported.
        let worked = [operation(2, RECOVER_KIND, Succeeded)];
        assert_eq!(recovery(&project, &dev, &worked), None);
    }

    #[test]
    fn status_queries_take_env_only() {
        assert_eq!(env_of(None).unwrap(), "development");
        assert_eq!(env_of(Some("env=staging")).unwrap(), "staging");
        assert!(env_of(Some("service=web")).is_err());
        assert!(env_of(Some("other=1")).is_err());
    }
}
