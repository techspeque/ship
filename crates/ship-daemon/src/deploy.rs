//! Dockerfile deployments (phase-1-ws-1.7): a revision with a Dockerfile
//! becomes a release running as a single-service Compose project. A
//! revision whose build definition is a Compose file takes the same
//! operation through [`crate::compose_import`] (phase-1-ws-1.8). Every
//! release's directory names the files that define it ([`FILES_FILE`]), so
//! a failure brings the previous release back the same way for both.
//!
//! One `deploy` operation, serialised on its environment (ADR-0011), moves
//! through:
//!
//! - `validating`: the build definition is chosen ([`deploy::detect`]);
//!   the deployment is recorded with the release serving now as its
//!   previous release (ADR-0007).
//! - `building`: a Compose file Ship generates, outside the snapshot, under
//!   `<state>/releases/<release id>/`, with Ship's labels override, is
//!   built in one of the host's build slots; every line goes to the
//!   operation's log.
//! - `preparing`: the built image is read back (id, `EXPOSE`, `VOLUME`);
//!   `--port` is mapped by the `EXPOSE` rule; the publish address is
//!   resolved (`publish.address`, `auto` asking the host's tailnet) and
//!   probed for a conflict; the service's config values and secrets are
//!   written to the release's env file and its override
//!   ([`crate::config::prepare`]); the final file is written and the
//!   release recorded.
//! - `deploying`: `compose up` replaces the environment's containers.
//! - `verifying`: the new release's container must pass its health check
//!   (`healthy`) or, with none, still run unrestarted after the settle
//!   period (`running_unverified`, ADR-0006 rule 2).
//!
//! A service whose definition is the same as under the release serving now
//! is *kept* (fix-0013): its image is named by its content
//! ([`content_tag`]), and its containers keep the `dev.ship.release` label
//! they carry ([`Carried`]), so the release's files describe it exactly as
//! it runs and `compose up` leaves it alone.
//!
//! Then the environment's routes are replaced and the deployment
//! succeeds. A failure before `deploying` touched nothing; one after it
//! brings the previous release's own generated files up again, so its
//! containers are recreated with their volumes (Human, 2026-11-27), or,
//! with no previous release, stops the new container and keeps it as
//! evidence. Either way the deployment is `failed` and the operation's
//! failure names the phase (ADR-0011 rule 7).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use ship_core::api::PUBLISH_ADDRESS_KEY;
use ship_core::deploy::{self, BuildKind, DetectError, PortMapping, PortSpec, PublishAddress};
use ship_core::{
    DeploymentResult, DesiredState, EnvironmentId, ErrorCode, FailureDetail, OperationId,
    OperationPhase, ReleaseId, RouteProvider, RouteStatus, ServiceKind, ServiceStatus,
    compose_project_name,
};
use ship_docker::labels::RELEASE_LABEL;
use ship_docker::{
    ComposeFiles, ComposeProject, DeployLabels, DockerError, ImageInfo, Line, Runner, Selector,
    UpOptions, compose, containers, inspect_image, labels_override, tag_image,
};
use ship_net::TailnetAddress;
use ship_store::{
    Deployment, Environment, NewDeployment, NewRelease, NewRoute, NewService, Project, Release,
    Revision, Route, Service, Store,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::compose_import;
use crate::queue::{Context, JobFailure};
use crate::upload::snapshot_dir;

/// Directory under the state directory holding one directory of generated
/// files per release.
pub const RELEASES_DIR: &str = "releases";
/// The generated Compose file of a release (JSON, which Compose reads as
/// YAML).
pub const COMPOSE_FILE: &str = "compose.yaml";
/// The labels override of a release.
pub const LABELS_FILE: &str = "labels.yaml";
/// The one service of a Dockerfile project.
pub const SERVICE: &str = "web";
/// Docker's restart policy for the service: restarted after a crash or a
/// reboot, but never after `compose stop` (ADR-0006 rule 6).
pub const RESTART_POLICY: &str = "unless-stopped";

/// The generated files of `release`.
pub fn release_dir(state_dir: &Path, release: ReleaseId) -> PathBuf {
    state_dir.join(RELEASES_DIR).join(release.to_string())
}

/// Which files define a release: its project directory and its Compose
/// files in order (JSON, `{ "directory": …, "files": [ … ] }`). Holds paths
/// only. A release from before it was written (phase-1-ws-1.7) is
/// [`COMPOSE_FILE`] and [`LABELS_FILE`] in its own directory.
pub const FILES_FILE: &str = "files.json";

/// The id of the operation that created a release's directory, written
/// before anything else in it.
pub const OPERATION_FILE: &str = "operation";

/// The tag a release's image is built under: `ship_<env id>-web:<release id>`.
pub fn image_tag(environment: EnvironmentId, release: ReleaseId) -> String {
    service_image_tag(environment, SERVICE, release)
}

/// The tag Ship builds `service`'s image under for `release`, when the
/// Compose file names none: `ship_<env id>-<service>:<release id>`.
pub fn service_image_tag(environment: EnvironmentId, service: &str, release: ReleaseId) -> String {
    format!("{}-{service}:{release}", compose_project_name(&environment))
}

/// The tag Ship gives an image it built for `service`, by its content:
/// `ship_<env id>-<service>:<the 64 hex digits of the SHA-256 of its
/// content>` ([`ImageInfo::content`]), not of its id: the containerd image
/// store gives each build of the same content a new id (f-065). The same
/// content always has the same tag and the tag never moves
/// ([`tag_by_content`]), so an unchanged service's files name the same
/// image from one release to the next, and an earlier release's files
/// still name its own image (fix-0013).
pub fn content_tag(environment: EnvironmentId, service: &str, image: &ImageInfo) -> String {
    let digest = Sha256::digest(image.content.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{service}:{hex}", compose_project_name(&environment))
}

/// Which release each service's containers carry as `dev.ship.release`
/// under a release (JSON, `{ "kept": { "<service>": "<release id>" } }`):
/// ids only. A service not named carries the release itself, as does every
/// service of a release written before the file (fix-0013).
pub const CONTAINERS_FILE: &str = "containers.json";

/// The release each service's containers carry under a release: the
/// release itself, or for a kept service the earlier release whose
/// containers it kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    release: ReleaseId,
    kept: BTreeMap<String, ReleaseId>,
}

impl Carried {
    /// Every service carries `release`.
    pub fn new(release: ReleaseId) -> Carried {
        Carried::with_kept(release, BTreeMap::new())
    }

    pub fn with_kept(release: ReleaseId, kept: BTreeMap<String, ReleaseId>) -> Carried {
        Carried { release, kept }
    }

    /// `release`'s [`CONTAINERS_FILE`]. A missing file keeps nothing; one
    /// that does not read back is logged and keeps nothing.
    pub fn read(state_dir: &Path, release: ReleaseId) -> Carried {
        let path = release_dir(state_dir, release).join(CONTAINERS_FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    tracing::error!(release = %release, error = %e, "a release's containers file cannot be read");
                }
                return Carried::new(release);
            }
        };
        let kept = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("kept").and_then(Value::as_object).cloned())
            .and_then(|m| {
                m.into_iter()
                    .map(|(k, v)| Some((k, v.as_str()?.parse().ok()?)))
                    .collect::<Option<BTreeMap<String, ReleaseId>>>()
            });
        match kept {
            Some(kept) => Carried::with_kept(release, kept),
            None => {
                tracing::error!(release = %release, "a release's containers file is malformed");
                Carried::new(release)
            }
        }
    }

    pub fn release(&self) -> ReleaseId {
        self.release
    }

    /// The kept services, each with the release its containers carry.
    pub fn kept(&self) -> &BTreeMap<String, ReleaseId> {
        &self.kept
    }

    /// The release `service`'s containers carry.
    pub fn of(&self, service: &str) -> ReleaseId {
        self.kept.get(service).copied().unwrap_or(self.release)
    }

    /// Writes the [`CONTAINERS_FILE`] into the release directory `dir`.
    pub(crate) fn write(&self, dir: &Path) -> Result<(), JobFailure> {
        let kept: Map<String, Value> = self
            .kept
            .iter()
            .map(|(k, v)| (k.clone(), json!(v.to_string())))
            .collect();
        write_file(
            &dir.join(CONTAINERS_FILE),
            json!({ "kept": kept }).to_string().as_bytes(),
        )
    }
}

/// The files that define `release`, from its [`FILES_FILE`].
pub fn release_files(state_dir: &Path, release: ReleaseId) -> Result<ComposeFiles, DockerError> {
    let dir = release_dir(state_dir, release);
    let manifest = match fs::read(dir.join(FILES_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return ComposeFiles::new(&dir, [dir.join(COMPOSE_FILE), dir.join(LABELS_FILE)]);
        }
        Err(e) => {
            return Err(DockerError::InvalidArgument(format!(
                "the files of release {release} cannot be read: {e}"
            )));
        }
    };
    let bad = || {
        DockerError::InvalidArgument(format!(
            "the {FILES_FILE} of release {release} is malformed"
        ))
    };
    let v: Value = serde_json::from_slice(&manifest).map_err(|_| bad())?;
    let directory = v["directory"].as_str().ok_or_else(bad)?;
    let files: Vec<PathBuf> = v["files"]
        .as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|f| f.as_str().map(PathBuf::from).ok_or_else(bad))
        .collect::<Result<_, _>>()?;
    // The interpolation env files (fix-0012); none before them. One that
    // is gone (pruned with the release's env files) is left out, so
    // Compose names a variable it then lacks rather than a missing file.
    let env_files: Vec<PathBuf> = match &v["env_files"] {
        Value::Null => Vec::new(),
        Value::Array(list) => list
            .iter()
            .map(|f| f.as_str().map(PathBuf::from).ok_or_else(bad))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|p| p.exists())
            .collect(),
        _ => return Err(bad()),
    };
    ComposeFiles::new(directory, files)?.with_env_files(env_files)
}

/// Writes `files` as the [`FILES_FILE`] of the release in `dir`: paths
/// only, never what an env file holds.
pub(crate) fn write_manifest(dir: &Path, files: &ComposeFiles) -> Result<(), JobFailure> {
    let text = |p: &Path| path_text(p).map(Value::String);
    let list = |paths: &[PathBuf]| -> Result<Vec<Value>, JobFailure> {
        paths.iter().map(|f| text(f)).collect()
    };
    let manifest = json!({
        "directory": text(files.directory())?,
        "files": list(files.files())?,
        "env_files": list(files.env_files())?,
    });
    write_file(&dir.join(FILES_FILE), manifest.to_string().as_bytes())
}

/// How long the steps of a deployment may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeploySettings {
    /// A service with no health check must still be running, unrestarted,
    /// this long after `up` to be `running_unverified`.
    pub settle: Duration,
    /// Longest the `verifying` phase waits for a verdict.
    pub verify_timeout: Duration,
    /// Longest `compose config`, `up` or `stop` may run.
    pub step_timeout: Duration,
    /// How often `verifying` looks at the container.
    pub poll: Duration,
}

impl Default for DeploySettings {
    fn default() -> Self {
        DeploySettings {
            settle: Duration::from_secs(5),
            verify_timeout: Duration::from_secs(120),
            step_timeout: Duration::from_secs(300),
            poll: Duration::from_secs(1),
        }
    }
}

/// What deployments need from the daemon.
#[derive(Debug, Clone)]
pub struct Deployer {
    store: Store,
    docker: Runner,
    state_dir: PathBuf,
    settings: DeploySettings,
    build_timeout: Duration,
    tailnet: Arc<dyn TailnetAddress>,
}

impl Deployer {
    pub fn new(
        store: Store,
        docker: Runner,
        state_dir: &Path,
        settings: DeploySettings,
        build_timeout: Duration,
        tailnet: Arc<dyn TailnetAddress>,
    ) -> Deployer {
        Deployer {
            store,
            docker,
            state_dir: state_dir.to_path_buf(),
            settings,
            build_timeout,
            tailnet,
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub(crate) fn docker(&self) -> &Runner {
        &self.docker
    }

    pub(crate) fn build_timeout(&self) -> Duration {
        self.build_timeout
    }

    /// Where a published port binds now: the `publish.address` setting,
    /// `auto` resolved through the host's tailnet.
    pub async fn publish_ip(&self) -> Result<(IpAddr, String), JobFailure> {
        let setting = self.store.host_setting(PUBLISH_ADDRESS_KEY).await?;
        let value = match &setting {
            Some(s) => s.value.parse::<PublishAddress>().map_err(|_| {
                JobFailure::new(ErrorCode::Internal, "the stored publish.address is invalid")
            })?,
            None => PublishAddress::Auto,
        };
        Ok(match value {
            PublishAddress::Fixed(ip) => (ip, format!("publish.address is {ip}")),
            PublishAddress::Auto => match self.tailnet.ipv4().await {
                Some(v4) => (
                    IpAddr::V4(v4),
                    format!("publish.address is auto: the host's tailnet address {v4}"),
                ),
                None => (
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    "publish.address is auto: the host has no tailnet, so 127.0.0.1".to_owned(),
                ),
            },
        })
    }
}

/// One deployment to run.
#[derive(Debug, Clone)]
pub struct DeployJob {
    pub project: Project,
    /// The project's environment being deployed to.
    pub environment: Environment,
    /// A revision of the project.
    pub revision: Revision,
    /// `--file`: relative to the revision's root.
    pub file: Option<String>,
    /// `--port`.
    pub port: Option<PortSpec>,
    /// The operator confirmed the Compose file's confirm items.
    pub confirm: bool,
    /// The operator brings a removed environment back (`--recreate`).
    pub recreate: bool,
}

/// The audit action of a push that brought a removed environment back.
pub const RECREATE_ACTION: &str = "recreate";

/// A deployment that succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deployed {
    pub deployment: Deployment,
    pub release: Release,
    pub status: ServiceStatus,
    /// The address recorded on the route, when a port is published.
    pub endpoint: Option<String>,
}

/// Runs `job` inside the operation `ctx`. Public so an operation that
/// carries an upload before it (`ship push`) runs the same steps.
pub async fn run(ctx: &Context, d: &Deployer, job: &DeployJob) -> Result<Deployed, JobFailure> {
    ctx.continue_in(
        OperationPhase::Validating,
        &format!(
            "checking revision {} for a build definition",
            job.revision.id
        ),
    )
    .await?;
    // Read again under the environment's lock: an operation queued before
    // this one may have stopped or removed it.
    let env = &d.store.get_environment(job.environment.id).await?;
    if env.desired_state == DesiredState::Removed {
        if !job.recreate {
            return Err(recreate_required(d, env).await);
        }
        ctx.log(
            "the environment was removed; recreating it with its named volumes and its \
             history, as asked (--recreate)",
        )
        .await?;
    }
    let snapshot = snapshot_dir(&d.state_dir, &job.revision.source_ref);
    if !snapshot.is_dir() {
        tracing::error!(revision = %job.revision.id, "the snapshot of a revision is missing");
        return Err(JobFailure::new(
            ErrorCode::Internal,
            format!("the snapshot of revision {} is missing", job.revision.id),
        ));
    }
    let detected =
        deploy::detect(job.file.as_deref(), |p| is_file(&snapshot, p)).map_err(detect_failure)?;
    if let Some(note) = &detected.note {
        ctx.log(note).await?;
    }
    // A Compose file is read and put through the trust profile before
    // anything is recorded: a rejected or unconfirmed file leaves no
    // deployment behind (ADR-0008 rules 2 and 3).
    let compose = match detected.kind {
        BuildKind::Compose => {
            if job.port.is_some() {
                return Err(JobFailure::new(
                    ErrorCode::InvalidRequest,
                    format!(
                        "--port applies to a Dockerfile; {} publishes the ports it declares",
                        detected.path
                    ),
                ));
            }
            Some(compose_import::check(ctx, d, job, &snapshot, &detected.path).await?)
        }
        BuildKind::Dockerfile => {
            ctx.log(&format!("deploying {} as service {SERVICE}", detected.path))
                .await?;
            None
        }
    };

    let history = d.store.list_deployments(env.id).await?;
    // Newest first: the release serving now, and the oldest release, which
    // created the environment's networks and volumes.
    let previous = history
        .iter()
        .find(|x| x.result == Some(DeploymentResult::Succeeded))
        .and_then(|x| x.release_id);
    let first_release = history.iter().rev().find_map(|x| x.release_id);
    let deployment = d
        .store
        .create_deployment_with(
            &NewDeployment {
                environment_id: env.id,
                revision_id: job.revision.id,
                operation_id: ctx.operation_id(),
                previous_release_id: previous,
            },
            Some(&deploy_options(job.file.as_deref(), job.port)),
        )
        .await?;

    // What the operator stopped stays stopped if this attempt fails.
    let halted: Vec<String> = match env.desired_state {
        DesiredState::Running => d
            .store
            .list_services(env.id)
            .await?
            .into_iter()
            .filter(|s| s.desired_state == DesiredState::Stopped)
            .map(|s| s.name)
            .collect(),
        DesiredState::Stopped | DesiredState::Removed => Vec::new(),
    };
    let mut attempt = Attempt {
        environment: env.id,
        project: ComposeProject::new(env.id),
        previous,
        release: None,
        started: false,
        routes_before: None,
        stopped: env.desired_state == DesiredState::Stopped,
        removed: env.desired_state == DesiredState::Removed,
        halted,
    };
    let outcome = match compose {
        Some(checked) => {
            compose_import::steps(
                ctx,
                d,
                job,
                &deployment,
                first_release,
                checked,
                &mut attempt,
            )
            .await
        }
        None => {
            let steps = Steps {
                ctx,
                d,
                job,
                snapshot,
                dockerfile: detected.path,
                deployment: &deployment,
                first_release,
            };
            steps.run(&mut attempt).await
        }
    };
    let result = match outcome {
        Ok(deployed) => asked_running(ctx, d, env, &deployed)
            .await
            .map(|()| deployed),
        Err(failure) => {
            attempt.undo(ctx, d).await;
            if let Err(e) = d
                .store
                .finish_deployment(deployment.id, DeploymentResult::Failed)
                .await
            {
                tracing::error!(error = %e, deployment = %deployment.id, "could not record a failed deployment");
            }
            Err(failure)
        }
    };
    // Values stay on disk only for the release serving now and, after a
    // success, the one a later failure would bring back.
    let keep: Vec<ReleaseId> = match &result {
        Ok(deployed) => std::iter::once(deployed.release.id)
            .chain(previous)
            .collect(),
        Err(_) => previous.into_iter().collect(),
    };
    crate::config::prune(d, env.id, attempt.release, &keep).await;
    result
}

/// The options a deploy records (`--file`, `--port`), as JSON, so
/// `ship redeploy` can repeat it ([`recorded_options`]).
pub fn deploy_options(file: Option<&str>, port: Option<PortSpec>) -> String {
    json!({ "file": file, "port": port.map(|p| p.to_string()) }).to_string()
}

/// The `--file` and `--port` a deployment recorded; none for a deployment
/// that recorded no options (from before migration 0005). Recorded text
/// that does not read back is [`ErrorCode::Internal`].
pub fn recorded_options(
    options: Option<&str>,
) -> Result<(Option<String>, Option<PortSpec>), JobFailure> {
    let Some(text) = options else {
        return Ok((None, None));
    };
    let bad = || {
        JobFailure::new(
            ErrorCode::Internal,
            "the deployment's options are malformed",
        )
    };
    let v: Value = serde_json::from_str(text).map_err(|_| bad())?;
    let file = match &v["file"] {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => return Err(bad()),
    };
    let port = match &v["port"] {
        Value::Null => None,
        Value::String(s) => Some(s.parse().map_err(|_| bad())?),
        _ => return Err(bad()),
    };
    Ok((file, port))
}

/// The failure of a deployment to a removed environment without
/// `--recreate`: `confirmation_required`, before anything is recorded,
/// naming the named volumes a recreate would attach again (Human,
/// 2026-11-28).
async fn recreate_required(d: &Deployer, env: &Environment) -> JobFailure {
    let volumes = match removed_volumes(d, env).await {
        Some(v) if v.is_empty() => "it has no named volume".to_owned(),
        Some(v) => format!("its named volumes are reattached: {}", v.join(", ")),
        None => "its named volumes, if it has any, are reattached".to_owned(),
    };
    JobFailure::new(
        ErrorCode::ConfirmationRequired,
        format!(
            "{}; pushing again recreates it, with its history; {volumes}. Push with \
             --recreate, or confirm on a terminal",
            ship_core::api::RECREATE_REQUIRED
        ),
    )
}

/// The named volumes of the release that served before `env` was removed,
/// as `compose config` reads its files; `None` when that cannot be told.
async fn removed_volumes(d: &Deployer, env: &Environment) -> Option<Vec<String>> {
    let history = d.store.list_deployments(env.id).await.ok()?;
    let release = history.iter().find_map(|x| match x.action {
        ship_core::DeploymentAction::Remove => x.previous_release_id,
        ship_core::DeploymentAction::Deploy => x.release_id,
    })?;
    let files = release_files(&d.state_dir, release).ok()?;
    let config = compose::config(&d.docker, &ComposeProject::new(env.id), &files)
        .await
        .ok()?;
    let volumes = config.expose().get("volumes").and_then(Value::as_object);
    Some(
        volumes
            .into_iter()
            .flatten()
            .map(|(key, v)| {
                v.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(key)
                    .to_owned()
            })
            .collect(),
    )
}

/// After a deployment succeeded: what it asked for is recorded. A removed
/// environment is `running` again through this deployment, a stopped one
/// `running`, and every service `running`: a deployment starts everything
/// it deploys.
async fn asked_running(
    ctx: &Context,
    d: &Deployer,
    env: &Environment,
    deployed: &Deployed,
) -> Result<(), JobFailure> {
    match env.desired_state {
        DesiredState::Removed => {
            d.store
                .recreate_environment(env.id, deployed.deployment.id)
                .await?;
            d.store
                .append_audit_event(&ship_store::NewAuditEvent {
                    actor: crate::settings::OPERATOR,
                    action: RECREATE_ACTION,
                    target: &env.id.to_string(),
                    detail: Some(&json!({ "deployment": deployed.deployment.id }).to_string()),
                })
                .await?;
            ctx.log("the environment is running again").await?;
        }
        DesiredState::Stopped => {
            d.store
                .set_desired_state(env.id, DesiredState::Running)
                .await?;
            ctx.log("the environment was stopped; the deployment runs it again")
                .await?;
        }
        DesiredState::Running => {}
    }
    if d.store.set_services_running(env.id).await? > 0 {
        ctx.log("services that were stopped run again with this release")
            .await?;
    }
    Ok(())
}

/// Whether `rel` names a regular file inside `root`. Snapshots hold no
/// symlinks (ADR-0005 rule 5); a link would not count anyway.
fn is_file(root: &Path, rel: &str) -> bool {
    fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.is_file())
}

fn detect_failure(e: DetectError) -> JobFailure {
    let code = match e {
        DetectError::NoDefinition => ErrorCode::NoBuildDefinition,
        DetectError::InvalidPath(_) | DetectError::Missing(_) => ErrorCode::InvalidRequest,
    };
    JobFailure::new(code, e.to_string())
}

/// What a failure must undo.
pub(crate) struct Attempt {
    pub(crate) environment: EnvironmentId,
    pub(crate) project: ComposeProject,
    pub(crate) previous: Option<ReleaseId>,
    /// The new release's id, from when its directory is allocated: before
    /// the release is recorded, its env files are known by this alone.
    pub(crate) release: Option<ReleaseId>,
    /// `compose up` has run for the new release.
    pub(crate) started: bool,
    /// The environment's routes before this attempt replaced them; `None`
    /// until it did.
    pub(crate) routes_before: Option<Vec<Route>>,
    /// The environment was desired `stopped`: the previous release brought
    /// back after a failure is stopped again.
    pub(crate) stopped: bool,
    /// The environment was removed (`--recreate`): it has no containers to
    /// keep.
    pub(crate) removed: bool,
    /// Services the operator stopped one by one: stopped again likewise.
    pub(crate) halted: Vec<String>,
}

impl Attempt {
    /// After a failure: the environment's routes put back if this attempt
    /// replaced them; nothing more if the new release never started; else
    /// the previous release brought up again from its own files, or, with
    /// none, the new container stopped and kept. Problems are logged; the
    /// original failure stands.
    async fn undo(&self, ctx: &Context, d: &Deployer) {
        if let Some(before) = &self.routes_before {
            let routes: Vec<NewRoute> = before
                .iter()
                .map(|r| NewRoute {
                    service_id: r.service_id,
                    provider: r.provider,
                    address: r.address.clone(),
                    status: r.status,
                })
                .collect();
            if let Err(e) = d.store.replace_routes(self.environment, &routes).await {
                tracing::error!(error = %e, environment = %self.environment, "could not put the previous routes back");
                let _ = ctx.log("putting the previous routes back failed").await;
            }
        }
        if !self.started {
            return;
        }
        let outcome = match self.previous {
            Some(previous) => {
                let _ = ctx
                    .log(&format!("bringing release {previous} up again"))
                    .await;
                match release_files(&d.state_dir, previous) {
                    Ok(files) => match up(ctx, d, &self.project, &files).await {
                        Ok(()) => self.halt_again(ctx, d, previous).await,
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
            }
            None => {
                let _ = ctx
                    .log(
                        "there is no earlier release; stopping the new containers and keeping \
                         them for inspection",
                    )
                    .await;
                stop(ctx, d, &self.project)
                    .await
                    .map(|()| "the new containers are stopped".to_owned())
            }
        };
        let line = match outcome {
            Ok(done) => done,
            Err(e) => format!("putting the previous state back failed: {e}"),
        };
        let _ = ctx.log(&line).await;
    }

    /// After the previous release came back: what the operator stopped is
    /// stopped again, so a failed deployment never starts it (ADR-0006
    /// rule 6).
    async fn halt_again(
        &self,
        ctx: &Context,
        d: &Deployer,
        previous: ReleaseId,
    ) -> Result<String, DockerError> {
        if self.stopped {
            stop(ctx, d, &self.project).await?;
            return Ok(format!(
                "release {previous} is back, stopped as the environment was"
            ));
        }
        if !self.halted.is_empty() {
            stop_services(ctx, d, &self.project, &self.halted).await?;
            return Ok(format!(
                "release {previous} is running again; {} stay stopped",
                self.halted.join(", ")
            ));
        }
        Ok(format!("release {previous} is running again"))
    }
}

/// Decides which services of the new release `release` are kept
/// (fix-0013), writes its [`CONTAINERS_FILE`] into its directory `dir` and
/// logs each kept service. `files` are the release's final files. The
/// caller writes the labels override again when something is kept.
pub(crate) async fn keep(
    ctx: &Context,
    d: &Deployer,
    attempt: &Attempt,
    release: ReleaseId,
    dir: &Path,
    files: &ComposeFiles,
) -> Result<Carried, JobFailure> {
    let carried = Carried::with_kept(release, unchanged(ctx, d, attempt, dir, files).await?);
    carried.write(dir)?;
    for (name, from) in carried.kept() {
        ctx.log(&format!(
            "{name} is unchanged; its containers, from release {from}, are kept"
        ))
        .await?;
    }
    Ok(carried)
}

/// The services whose definition in `files` (the new release's, in `dir`)
/// is the one they have under the release serving now, each with the
/// release its containers carry. Equal means: the same entry in `compose
/// config` of both releases' files once [`comparable`], and the same config
/// stamp (names, values and secrets' backend references; never a value).
/// Nothing is kept with no release serving, for an environment brought
/// back from `removed`, or when the serving release's files cannot be read.
async fn unchanged(
    ctx: &Context,
    d: &Deployer,
    attempt: &Attempt,
    dir: &Path,
    files: &ComposeFiles,
) -> Result<BTreeMap<String, ReleaseId>, JobFailure> {
    let mut kept = BTreeMap::new();
    let Some(previous) = attempt.previous else {
        return Ok(kept);
    };
    if attempt.removed {
        return Ok(kept);
    }
    let before = match release_files(&d.state_dir, previous) {
        Ok(f) => compose::config(&d.docker, &attempt.project, &f).await.ok(),
        Err(_) => None,
    };
    let Some(before) = before else {
        // The error is not logged: `compose config` may quote a value.
        ctx.log(&format!(
            "the files of release {previous} cannot be read; every service is started anew"
        ))
        .await?;
        return Ok(kept);
    };
    let now = compose::config(&d.docker, &attempt.project, files)
        .await
        .map_err(|e| docker_failure(e, ErrorCode::DeployFailed, "checking the release's files"))?;
    let carried = Carried::read(&d.state_dir, previous);
    let stamps_before = stamps(&release_dir(&d.state_dir, previous));
    let stamps_now = stamps(dir);
    let services = |c: &ship_docker::ComposeConfig| {
        c.expose()
            .get("services")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let old = services(&before);
    for (name, def) in services(&now) {
        let Some(was) = old.get(&name) else {
            continue;
        };
        if comparable(&def) == comparable(was) && stamps_before.get(&name) == stamps_now.get(&name)
        {
            let from = carried.of(&name);
            kept.insert(name, from);
        }
    }
    Ok(kept)
}

/// A service's `compose config` entry without what differs between
/// releases of the same definition: `build` (its context is each
/// revision's snapshot), `env_file` (each release's own files; their
/// content is compared by the config stamp) and the value of
/// `dev.ship.release`.
pub(crate) fn comparable(service: &Value) -> Value {
    let mut out = service.clone();
    if let Some(map) = out.as_object_mut() {
        map.remove("build");
        map.remove("env_file");
        if let Some(labels) = map.get_mut("labels").and_then(Value::as_object_mut) {
            labels.remove(RELEASE_LABEL);
        }
    }
    out
}

/// Each service's config stamp in the release directory `dir`
/// ([`crate::config::STAMPS_FILE`]); none when it cannot be read.
fn stamps(dir: &Path) -> BTreeMap<String, String> {
    fs::read(dir.join(crate::config::STAMPS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| v.get("services").and_then(Value::as_object).cloned())
        .map(|m| {
            m.into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// The restart counts of the kept services' containers before `up`, by
/// container id: a kept container may have restarted long before this
/// deployment, and only a restart during it counts. No Docker call when
/// nothing is kept.
pub(crate) async fn restarts_before(
    d: &Deployer,
    environment: EnvironmentId,
    carried: &Carried,
) -> Result<BTreeMap<String, u64>, JobFailure> {
    if carried.kept().is_empty() {
        return Ok(BTreeMap::new());
    }
    let found = containers(&d.docker, &Selector::environment(environment))
        .await
        .map_err(|e| docker_failure(e, ErrorCode::DeployFailed, "reading the containers"))?;
    Ok(found
        .into_iter()
        .filter(|c| {
            c.compose_service
                .as_deref()
                .is_some_and(|s| carried.kept().contains_key(s))
        })
        .map(|c| (c.id, c.restart_count))
        .collect())
}

/// The steps after the deployment is recorded.
struct Steps<'a> {
    ctx: &'a Context,
    d: &'a Deployer,
    job: &'a DeployJob,
    snapshot: PathBuf,
    dockerfile: String,
    deployment: &'a Deployment,
    first_release: Option<ReleaseId>,
}

impl Steps<'_> {
    async fn run(&self, attempt: &mut Attempt) -> Result<Deployed, JobFailure> {
        let (ctx, d, env) = (self.ctx, self.d, &self.job.environment);
        let service = d
            .store
            .ensure_service(
                env.id,
                &NewService {
                    name: SERVICE.to_owned(),
                    kind: ServiceKind::Web,
                    port: None,
                },
            )
            .await?;
        let release_id = d.store.allocate_release_id()?;
        attempt.release = Some(release_id);
        let dir = release_dir(&d.state_dir, release_id);
        create_release_dir(&d.state_dir, &dir, ctx.operation_id())?;
        let mut labels = DeployLabels {
            project: self.job.project.id,
            environment: env.id,
            release: release_id,
            services: [(SERVICE.to_owned(), service.id)].into(),
            shared_release: self.first_release.unwrap_or(release_id),
            kept: BTreeMap::new(),
        };
        let mut shape = Shape {
            context: path_text(&self.snapshot)?,
            dockerfile: self.dockerfile.clone(),
            image: image_tag(env.id, release_id),
            publish: None,
            volumes: Vec::new(),
            config: Value::Null,
        };

        // building
        ctx.enter(OperationPhase::Building, &format!("building {SERVICE}"))
            .await?;
        let files = write_files(d, &attempt.project, &dir, &shape, &labels).await?;
        let forward = LogForward::start(ctx);
        let built = ctx
            .build(async {
                let mut sink = forward.sink();
                compose::build(
                    &d.docker,
                    &attempt.project,
                    &files,
                    &[SERVICE],
                    d.build_timeout,
                    &mut sink,
                )
                .await
                .map_err(build_failure)
            })
            .await;
        forward.finish().await?;
        built?;

        // preparing
        ctx.enter(OperationPhase::Preparing, "reading the built image")
            .await?;
        let mut image = inspect_image(&d.docker, &shape.image)
            .await
            .map_err(|e| docker_failure(e, ErrorCode::DeployFailed, "reading the built image"))?;
        (shape.image, image.id) = tag_by_content(d, env.id, SERVICE, &image).await?;
        if let Some(spec) = self.job.port {
            let mapping = deploy::map_port(spec, &image.exposed)
                .map_err(|e| JobFailure::new(ErrorCode::InvalidRequest, e.to_string()))?;
            let (ip, why) = d.publish_ip().await?;
            ctx.log(&why).await?;
            let endpoint = SocketAddr::new(ip, mapping.host);
            let routes = d.store.list_routes(env.id).await?;
            let ours = routes.iter().any(|r| r.address == endpoint.to_string());
            if !ours {
                probe(endpoint, mapping)?;
            }
            ctx.log(&format!(
                "publishing {SERVICE} port {}/{} on {endpoint}",
                mapping.container, mapping.protocol
            ))
            .await?;
            shape.publish = Some((ip, mapping));
        }
        shape.volumes = volume_mounts(&image.volumes);
        for m in &shape.volumes {
            ctx.log(&format!(
                "VOLUME {} is kept in the named volume {}_{}",
                m.path,
                attempt.project.name(),
                m.name
            ))
            .await?;
        }
        // The values go in their own env file and override, added after
        // the build and after `compose config` read the generated file.
        let config =
            crate::config::prepare(ctx, d, env, std::slice::from_ref(&service), &dir).await?;
        shape.config = config.fingerprint.clone();
        let files = write_files(d, &attempt.project, &dir, &shape, &labels).await?;
        let mut files = config.files(files)?;
        let carried = keep(ctx, d, attempt, release_id, &dir, &files).await?;
        if !carried.kept().is_empty() {
            labels.kept = carried.kept().clone();
            files = config.files(write_files(d, &attempt.project, &dir, &shape, &labels).await?)?;
        }
        write_manifest(&dir, &files)?;
        let release = d
            .store
            .create_release_as(
                release_id,
                self.job.revision.id,
                &NewRelease {
                    images: std::slice::from_ref(&image.id),
                    config_fingerprint: &shape.fingerprint(),
                },
            )
            .await?;
        d.store
            .set_deployment_release(self.deployment.id, release.id)
            .await?;
        ctx.log(&format!("release {} (image {})", release.id, image.id))
            .await?;

        // deploying
        ctx.enter(OperationPhase::Deploying, "starting 1 service")
            .await?;
        let restarts = restarts_before(d, env.id, &carried).await?;
        attempt.started = true;
        up(ctx, d, &attempt.project, &files)
            .await
            .map_err(|e| up_failure(e, shape.endpoint()))?;

        // verifying
        ctx.enter(OperationPhase::Verifying, &format!("verifying {SERVICE}"))
            .await?;
        let status = verify(
            d,
            env.id,
            std::slice::from_ref(&service),
            &carried,
            &restarts,
        )
        .await?
        .first()
        .copied()
        .unwrap_or(ServiceStatus::Unknown);
        let verdict = match status {
            ServiceStatus::Healthy => format!("{SERVICE} is healthy"),
            _ => format!(
                "{SERVICE} is running with no health check, so it is {status}: running, not verified"
            ),
        };
        ctx.log(&verdict).await?;

        let endpoint = shape.endpoint().map(|e| e.to_string());
        let routes: Vec<NewRoute> = endpoint
            .iter()
            .map(|address| NewRoute {
                service_id: service.id,
                provider: RouteProvider::Port,
                address: address.clone(),
                status: RouteStatus::Confirmed,
            })
            .collect();
        // Replaced before the deployment succeeds; a failure from here on
        // (the log, the result) puts the previous routes back in `undo`.
        let before = d.store.list_routes(env.id).await?;
        d.store.replace_routes(env.id, &routes).await?;
        attempt.routes_before = Some(before);
        let line = match &endpoint {
            Some(address) => format!("Endpoint: {address}"),
            None => "Endpoint: not configured (no --port)".to_owned(),
        };
        ctx.log(&line).await?;
        let deployment = d
            .store
            .finish_deployment(self.deployment.id, DeploymentResult::Succeeded)
            .await?;
        Ok(Deployed {
            deployment,
            release,
            status,
            endpoint,
        })
    }
}

/// A named volume holding one of the image's `VOLUME` paths.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    name: String,
    path: String,
}

/// What the generated Compose file says.
#[derive(Debug, Clone)]
struct Shape {
    /// The snapshot: the build context.
    context: String,
    /// Relative to the context.
    dockerfile: String,
    image: String,
    publish: Option<(IpAddr, PortMapping)>,
    volumes: Vec<Mount>,
    /// The service's non-secret config ([`crate::config::Prepared`]), for
    /// the fingerprint only: no value is ever in the generated file.
    config: Value,
}

impl Shape {
    fn endpoint(&self) -> Option<SocketAddr> {
        self.publish
            .map(|(ip, mapping)| SocketAddr::new(ip, mapping.host))
    }

    /// The generated Compose file. Holds paths, names and ports only,
    /// never a configured value. Paths are literal: each `$` is written
    /// `$$`, so Compose's interpolation reads them back unchanged.
    fn document(&self) -> Value {
        let mut web = Map::new();
        web.insert(
            "build".to_owned(),
            json!({
                "context": literal(&self.context),
                "dockerfile": literal(&self.dockerfile),
            }),
        );
        web.insert("image".to_owned(), json!(self.image));
        web.insert("restart".to_owned(), json!(RESTART_POLICY));
        if let Some((ip, m)) = self.publish {
            web.insert(
                "ports".to_owned(),
                json!([{
                    "target": m.container,
                    "published": m.host.to_string(),
                    "host_ip": ip.to_string(),
                    "protocol": m.protocol.as_str(),
                }]),
            );
        }
        let mut doc = Map::new();
        if !self.volumes.is_empty() {
            let mounts: Vec<Value> = self
                .volumes
                .iter()
                .map(|m| json!({ "type": "volume", "source": m.name, "target": literal(&m.path) }))
                .collect();
            web.insert("volumes".to_owned(), Value::Array(mounts));
            let named: Map<String, Value> = self
                .volumes
                .iter()
                .map(|m| (m.name.clone(), json!({})))
                .collect();
            doc.insert("volumes".to_owned(), Value::Object(named));
        }
        let mut services = Map::new();
        services.insert(SERVICE.to_owned(), Value::Object(web));
        doc.insert("services".to_owned(), Value::Object(services));
        Value::Object(doc)
    }

    /// `sha256:<hex>` of the effective non-secret configuration: what Ship
    /// decided, without the ids and paths that differ per release (ADR-0007
    /// rule 3).
    fn fingerprint(&self) -> String {
        let publish = self.publish.map(|(ip, m)| {
            json!({
                "address": ip.to_string(),
                "host": m.host,
                "container": m.container,
                "protocol": m.protocol.as_str(),
            })
        });
        let volumes: Vec<Value> = self
            .volumes
            .iter()
            .map(|m| json!([m.name, m.path]))
            .collect();
        let canonical = json!({
            "kind": BuildKind::Dockerfile.as_str(),
            "dockerfile": self.dockerfile,
            "service": SERVICE,
            "restart": RESTART_POLICY,
            "publish": publish,
            "volumes": volumes,
            "config": self.config,
        });
        let digest = Sha256::digest(canonical.to_string().as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    }
}

/// `text` escaped for Compose interpolation: `$` is written `$$`.
pub(crate) fn literal(text: &str) -> String {
    text.replace('$', "$$")
}

/// One named volume per `VOLUME` path. The name depends on that exact path
/// alone, never on the image's other paths, so a path keeps its volume
/// across releases however paths are added or removed: a readable part
/// from the path (`/var/lib/data` gives `var-lib-data`) and the first 12
/// hex digits of the SHA-256 of the exact path, which tells apart paths
/// the readable part folds together (`/data`, `/DATA`, `/data/`).
fn volume_mounts(paths: &[String]) -> Vec<Mount> {
    paths
        .iter()
        .map(|path| Mount {
            name: volume_name(path),
            path: path.clone(),
        })
        .collect()
}

fn volume_name(path: &str) -> String {
    let words: Vec<String> = path
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let base = match words.join("-") {
        w if w.is_empty() => "volume".to_owned(),
        w => w,
    };
    let digest = Sha256::digest(path.as_bytes());
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{base}-{hex}")
}

pub(crate) fn path_text(path: &Path) -> Result<String, JobFailure> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        JobFailure::new(
            ErrorCode::Internal,
            "the state directory's path is not UTF-8",
        )
    })
}

/// Creates a new release's directory, holding from the start the id of the
/// `operation` creating it ([`OPERATION_FILE`]), so that what an
/// interrupted operation left half-made is known after a restart
/// ([`crate::recovery`]).
pub(crate) fn create_release_dir(
    state_dir: &Path,
    dir: &Path,
    operation: OperationId,
) -> Result<(), JobFailure> {
    let made = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir.join(RELEASES_DIR))
        .and_then(|()| fs::DirBuilder::new().mode(0o700).create(dir));
    made.map_err(|e| io_failure(&e, "the daemon could not create the release directory"))?;
    write_file(&dir.join(OPERATION_FILE), operation.to_string().as_bytes())
}

pub(crate) fn io_failure(e: &io::Error, message: &str) -> JobFailure {
    tracing::error!(error = %e, "{message}");
    if e.kind() == io::ErrorKind::StorageFull {
        JobFailure::new(
            ErrorCode::InsufficientStorage,
            "the state directory is full",
        )
    } else {
        JobFailure::new(ErrorCode::Internal, message)
    }
}

/// Writes `bytes` to `path` (mode 0600), replacing it.
pub(crate) fn write_file(path: &Path, bytes: &[u8]) -> Result<(), JobFailure> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| io_failure(&e, "the daemon could not write the generated Compose file"))
}

/// Writes the release's Compose file for `shape`, reads it back through
/// `compose config` and writes the labels override for it. The files
/// together define the release.
async fn write_files(
    d: &Deployer,
    project: &ComposeProject,
    dir: &Path,
    shape: &Shape,
    labels: &DeployLabels,
) -> Result<ComposeFiles, JobFailure> {
    let compose_path = dir.join(COMPOSE_FILE);
    let labels_path = dir.join(LABELS_FILE);
    let text = serde_json::to_string_pretty(&shape.document())
        .map_err(|_| JobFailure::new(ErrorCode::Internal, "could not write the Compose file"))?;
    write_file(&compose_path, text.as_bytes())?;
    let bare = ComposeFiles::new(dir, [compose_path.clone()]).map_err(internal_docker)?;
    let config = compose::config(&d.docker, project, &bare)
        .await
        .map_err(|e| docker_failure(e, ErrorCode::DeployFailed, "checking the Compose file"))?;
    let override_text = labels_override(&config, labels).map_err(internal_docker)?;
    write_file(&labels_path, override_text.as_bytes())?;
    ComposeFiles::new(dir, [compose_path, labels_path]).map_err(internal_docker)
}

/// Tags the image built for `service` by its content ([`content_tag`])
/// and returns the tag and the id of the image it names. When the tag
/// already names another image of the same content (an unchanged rebuild
/// on the containerd image store), it is not moved: the running containers
/// already use that image, and Compose recreates a container whose image
/// id differs (f-065).
pub(crate) async fn tag_by_content(
    d: &Deployer,
    environment: EnvironmentId,
    service: &str,
    image: &ImageInfo,
) -> Result<(String, String), JobFailure> {
    let tag = content_tag(environment, service, image);
    match inspect_image(&d.docker, &tag).await {
        Ok(named) if named.content == image.content && named.id != image.id => {
            return Ok((tag, named.id));
        }
        // Absent (`image inspect` prints no image, or exits non-zero), or
        // naming this very image: tagging it is harmless, and the tagging
        // reports any other failure.
        Ok(_) | Err(DockerError::Failed { .. } | DockerError::Malformed(_)) => {}
        Err(e) => {
            return Err(docker_failure(
                e,
                ErrorCode::DeployFailed,
                &format!("reading the image tag of {service}"),
            ));
        }
    }
    tag_image(&d.docker, &image.id, &tag).await.map_err(|e| {
        docker_failure(
            e,
            ErrorCode::DeployFailed,
            &format!("tagging the image of {service}"),
        )
    })?;
    Ok((tag, image.id.clone()))
}

pub(crate) fn internal_docker(e: DockerError) -> JobFailure {
    tracing::error!(error = %e, "the Docker adapter refused generated input");
    JobFailure::new(ErrorCode::Internal, e.to_string())
}

/// The failure for a Docker error: `docker_unavailable` when Docker did
/// not answer, `conflict` for an object without Ship's labels, else `code`.
pub(crate) fn docker_failure(e: DockerError, code: ErrorCode, what: &str) -> JobFailure {
    match e {
        DockerError::Unreachable(_) => JobFailure::new(ErrorCode::DockerUnavailable, e.to_string()),
        DockerError::Foreign { .. } => JobFailure::new(ErrorCode::Conflict, e.to_string()),
        e => JobFailure::new(code, format!("{what}: {e}")),
    }
}

pub(crate) fn build_failure(e: DockerError) -> JobFailure {
    match e {
        DockerError::Failed { status, .. } => JobFailure::new(
            ErrorCode::BuildFailed,
            match status.code() {
                Some(code) => format!("the image build exited {code}"),
                None => "the image build was killed".to_owned(),
            },
        ),
        DockerError::Timeout(after) => JobFailure::new(
            ErrorCode::BuildTimeout,
            format!("the build ran longer than {} s", after.as_secs()),
        ),
        e => docker_failure(e, ErrorCode::BuildFailed, "the image build failed"),
    }
}

/// Docker's words for a host port another process holds.
const PORT_TAKEN: &[&str] = &["port is already allocated", "address already in use"];

fn up_failure(e: DockerError, endpoint: Option<SocketAddr>) -> JobFailure {
    up_failure_of(e, endpoint, &format!("starting {SERVICE} failed"))
}

/// The failure of `compose up`: `port_conflict` when Docker says a host
/// port is taken, else `deploy_failed` saying `what`.
pub(crate) fn up_failure_of(
    e: DockerError,
    endpoint: Option<SocketAddr>,
    what: &str,
) -> JobFailure {
    if let DockerError::Failed { detail, .. } = &e {
        let lower = detail.to_ascii_lowercase();
        if PORT_TAKEN.iter().any(|m| lower.contains(m)) {
            let at = endpoint.map_or_else(|| "a published port".to_owned(), |e| e.to_string());
            return JobFailure::new(
                ErrorCode::PortConflict,
                format!("{at} is already in use on the host: {detail}"),
            );
        }
    }
    docker_failure(e, ErrorCode::DeployFailed, what)
}

/// Refuses an endpoint another process holds, before anything is started
/// (ADR-0010 rule 3). An unspecified address is not probed (the probe would
/// listen on every interface); a port the daemon may not bind (below 1024)
/// is left to Docker. Either way `up` still reports a conflict.
pub(crate) fn probe(endpoint: SocketAddr, mapping: PortMapping) -> Result<(), JobFailure> {
    if endpoint.ip().is_unspecified() {
        return Ok(());
    }
    let bound = match mapping.protocol {
        ship_core::deploy::Protocol::Tcp => TcpListener::bind(endpoint).map(drop),
        ship_core::deploy::Protocol::Udp => UdpSocket::bind(endpoint).map(drop),
    };
    match bound {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => Err(JobFailure::new(
            ErrorCode::PortConflict,
            format!(
                "{endpoint}/{} is already in use on the host; choose another --port",
                mapping.protocol
            ),
        )),
        Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => Err(JobFailure::new(
            ErrorCode::DeployFailed,
            format!(
                "{} is not an address of this host; check publish.address",
                endpoint.ip()
            ),
        )),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(e) => Err(JobFailure::new(
            ErrorCode::DeployFailed,
            format!("cannot publish on {endpoint}: {e}"),
        )),
    }
}

/// `compose up --remove-orphans` with its output in the log.
pub(crate) async fn up(
    ctx: &Context,
    d: &Deployer,
    project: &ComposeProject,
    files: &ComposeFiles,
) -> Result<(), DockerError> {
    let forward = LogForward::start(ctx);
    let result = {
        let mut sink = forward.sink();
        let options = UpOptions {
            remove_orphans: true,
        };
        let no_services: &[&str] = &[];
        compose::up(
            &d.docker,
            project,
            files,
            no_services,
            options,
            d.settings.step_timeout,
            &mut sink,
        )
        .await
    };
    let _ = forward.finish().await;
    result
}

/// `compose stop` with its output in the log.
async fn stop(ctx: &Context, d: &Deployer, project: &ComposeProject) -> Result<(), DockerError> {
    let no_services: &[&str] = &[];
    stop_services(ctx, d, project, no_services).await
}

/// `compose stop` of `services` (every one when empty) with its output in
/// the log.
pub(crate) async fn stop_services<S: AsRef<str> + Sync>(
    ctx: &Context,
    d: &Deployer,
    project: &ComposeProject,
    services: &[S],
) -> Result<(), DockerError> {
    let forward = LogForward::start(ctx);
    let result = {
        let mut sink = forward.sink();
        compose::stop(
            &d.docker,
            project,
            services,
            d.settings.step_timeout,
            &mut sink,
        )
        .await
    };
    let _ = forward.finish().await;
    result
}

/// How long one lifecycle step (`compose start`, `stop`, `restart`,
/// `down`) may take.
pub(crate) fn step_timeout(d: &Deployer) -> Duration {
    d.settings.step_timeout
}

/// Waits for the verdict on each service's containers of the release
/// (ADR-0006 rule 2): a passing health check is `healthy`; with no check,
/// still running and never restarted after the settle period is
/// `running_unverified`; a failing check, an exit, a restart or no verdict
/// in time fails, naming the service. Every service must pass in the same
/// observation: each poll judges every service afresh, so one that passed
/// earlier and fails later fails the deployment. The statuses come back in
/// the order of `services`. A service's containers are those carrying the
/// release `carried` gives it; a restart counts when the count rose above
/// the one in `restarts_before` (a kept container's, read before `up`).
pub(crate) async fn verify(
    d: &Deployer,
    environment: EnvironmentId,
    services: &[Service],
    carried: &Carried,
    restarts_before: &BTreeMap<String, u64>,
) -> Result<Vec<ServiceStatus>, JobFailure> {
    let started = tokio::time::Instant::now();
    let deadline = started + d.settings.verify_timeout;
    let selector = Selector::environment(environment);
    let failed = |message: String| JobFailure::new(ErrorCode::HealthCheckFailed, message);
    let mut last: Vec<Option<ServiceStatus>> = vec![None; services.len()];
    loop {
        let found = containers(&d.docker, &selector).await.map_err(|e| {
            docker_failure(e, ErrorCode::HealthCheckFailed, "reading the containers")
        })?;
        let mut verdicts: Vec<Option<ServiceStatus>> = vec![None; services.len()];
        for (i, service) in services.iter().enumerate() {
            let name = &service.name;
            let release = carried.of(name);
            // Every replica of the service in this release is judged; the
            // service passes only when all of them pass, and is `healthy`
            // only when all of them are.
            let replicas: Vec<_> = found
                .iter()
                .filter(|c| c.labels.release == release && c.labels.service == Some(service.id))
                .collect();
            if replicas.is_empty() {
                continue;
            }
            let mut verdict = Some(ServiceStatus::Healthy);
            let mut pending = None;
            for c in replicas {
                let status = ServiceStatus::from_observation(c.observation, DesiredState::Running);
                let restarts = c
                    .restart_count
                    .saturating_sub(restarts_before.get(&c.id).copied().unwrap_or(0));
                match status {
                    ServiceStatus::Healthy => {}
                    ServiceStatus::RunningUnverified if restarts > 0 => {
                        return Err(failed(format!(
                            "{name} restarted {restarts} times after starting"
                        )));
                    }
                    ServiceStatus::RunningUnverified if started.elapsed() >= d.settings.settle => {
                        verdict = verdict.map(|_| status);
                    }
                    ServiceStatus::RunningUnverified | ServiceStatus::Starting => {
                        verdict = None;
                        pending.get_or_insert(status);
                    }
                    ServiceStatus::Unhealthy => {
                        return Err(failed(format!("the health check of {name} failed")));
                    }
                    ServiceStatus::Failed
                    | ServiceStatus::Stopped
                    | ServiceStatus::Paused
                    | ServiceStatus::Unknown => {
                        let detail =
                            FailureDetail::from_observation(c.observation, DesiredState::Running)
                                .map(|f| format!(": {f}"))
                                .unwrap_or_default();
                        return Err(failed(format!("{name} is {status}{detail}")));
                    }
                }
            }
            last[i] = pending.or(verdict);
            verdicts[i] = verdict;
        }
        if verdicts.iter().all(Option::is_some) {
            return Ok(verdicts.into_iter().flatten().collect());
        }
        if tokio::time::Instant::now() >= deadline {
            let secs = d.settings.verify_timeout.as_secs();
            let (i, service) = services
                .iter()
                .enumerate()
                .find(|(i, _)| verdicts[*i].is_none())
                .expect("a service has no verdict yet");
            let name = &service.name;
            return Err(failed(match last[i] {
                None => format!("no container of {name} appeared within {secs} s"),
                Some(ServiceStatus::Starting) => {
                    format!("the health check of {name} did not pass within {secs} s")
                }
                Some(status) => format!("{name} was still {status} after {secs} s"),
            }));
        }
        tokio::time::sleep(d.settings.poll).await;
    }
}

/// Carries output lines from a synchronous sink to the operation's log.
pub(crate) struct LogForward {
    tx: mpsc::UnboundedSender<String>,
    task: JoinHandle<Result<(), JobFailure>>,
}

impl LogForward {
    pub(crate) fn start(ctx: &Context) -> LogForward {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let ctx = ctx.clone();
        let task = tokio::spawn(async move {
            let mut first_error = None;
            while let Some(line) = rx.recv().await {
                if first_error.is_none()
                    && let Err(e) = ctx.log(&line).await
                {
                    first_error = Some(e);
                }
            }
            first_error.map_or(Ok(()), Err)
        });
        LogForward { tx, task }
    }

    /// A sink for one adapter call; drop it before [`LogForward::finish`].
    pub(crate) fn sink(&self) -> impl FnMut(Line) + Send + 'static {
        let tx = self.tx.clone();
        move |line: Line| {
            let _ = tx.send(line.text);
        }
    }

    /// Waits until every line sent is logged.
    pub(crate) async fn finish(self) -> Result<(), JobFailure> {
        drop(self.tx);
        self.task.await.unwrap_or_else(|_| {
            Err(JobFailure::new(
                ErrorCode::Internal,
                "the operation log writer failed",
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ship_core::deploy::Protocol;
    use std::collections::BTreeSet;

    fn shape() -> Shape {
        Shape {
            context: "/var/lib/ship/snapshots/abc".to_owned(),
            dockerfile: "Dockerfile".to_owned(),
            image: "ship_env_x-web:rel_y".to_owned(),
            publish: None,
            volumes: Vec::new(),
            config: Value::Null,
        }
    }

    #[test]
    fn the_generated_file_publishes_on_the_address() {
        let mut s = shape();
        assert_eq!(
            s.document(),
            json!({ "services": { "web": {
                "build": { "context": "/var/lib/ship/snapshots/abc", "dockerfile": "Dockerfile" },
                "image": "ship_env_x-web:rel_y",
                "restart": "unless-stopped",
            }}})
        );
        let mapping = PortMapping {
            host: 8080,
            container: 3000,
            protocol: Protocol::Tcp,
        };
        s.publish = Some((IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9)), mapping));
        s.volumes = volume_mounts(&["/data".to_owned()]);
        let doc = s.document();
        assert_eq!(
            doc["services"]["web"]["ports"],
            json!([{ "target": 3000, "published": "8080", "host_ip": "100.64.0.9", "protocol": "tcp" }])
        );
        assert_eq!(
            doc["services"]["web"]["volumes"],
            json!([{ "type": "volume", "source": volume_name("/data"), "target": "/data" }])
        );
        assert_eq!(doc["volumes"], json!({ volume_name("/data"): {} }));
        assert_eq!(s.endpoint().unwrap().to_string(), "100.64.0.9:8080");
        let v6 = SocketAddr::new("fd7a::1".parse().unwrap(), 8080);
        assert_eq!(v6.to_string(), "[fd7a::1]:8080");
    }

    /// A Dockerfile, a context and a `VOLUME` path that Compose would
    /// interpolate if they were not escaped.
    fn dollar_shape(context: &str) -> Shape {
        Shape {
            context: context.to_owned(),
            dockerfile: "Dockerfile.${SHIP_REVIEW_UNSET_VAR:-wrong}".to_owned(),
            image: "ship_env_x-web:rel_y".to_owned(),
            publish: None,
            volumes: volume_mounts(&["/data/$SHIP_REVIEW_UNSET_VAR".to_owned()]),
            config: Value::Null,
        }
    }

    #[test]
    fn dollar_signs_in_paths_are_escaped_for_compose() {
        let s = dollar_shape("/state/$HOME/snapshots/abc");
        let doc = s.document();
        let web = &doc["services"]["web"];
        assert_eq!(web["build"]["context"], "/state/$$HOME/snapshots/abc");
        assert_eq!(
            web["build"]["dockerfile"],
            "Dockerfile.$${SHIP_REVIEW_UNSET_VAR:-wrong}"
        );
        assert_eq!(web["volumes"][0]["target"], "/data/$$SHIP_REVIEW_UNSET_VAR");
        let name = web["volumes"][0]["source"].as_str().unwrap();
        assert!(!name.contains('$'), "{name}");
        assert_eq!(literal("a$$b"), "a$$$$b");
    }

    /// `compose config` reads the generated file's paths back exactly.
    #[tokio::test]
    #[ignore = "needs a real Docker Engine; run by the CI docker job"]
    async fn real_compose_config_keeps_literal_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let context = root.join("ctx-$SHIP_REVIEW_UNSET_VAR");
        fs::create_dir(&context).unwrap();
        let context = context.to_str().unwrap().to_owned();
        let s = dollar_shape(&context);
        let file = root.join(COMPOSE_FILE);
        fs::write(&file, serde_json::to_string_pretty(&s.document()).unwrap()).unwrap();
        let files = ComposeFiles::new(&root, [file]).unwrap();
        let project = ComposeProject::new(EnvironmentId::from_parts(1_767_225_600_000, 7).unwrap());
        let config = compose::config(&Runner::docker(), &project, &files)
            .await
            .unwrap();
        // Compose may print a literal `$` as `$$` again; either way no
        // part of a path was interpolated.
        let read = |v: &Value| v.as_str().unwrap().replace("$$", "$");
        let web = &config.expose()["services"]["web"];
        assert_eq!(read(&web["build"]["context"]), context);
        assert_eq!(read(&web["build"]["dockerfile"]), s.dockerfile);
        assert_eq!(read(&web["volumes"][0]["target"]), s.volumes[0].path);
    }

    #[test]
    fn only_what_differs_per_release_is_left_out_of_the_comparison() {
        let entry = |context: &str, release: &str, env_file: &str, image: &str| {
            json!({
                "build": { "context": context, "dockerfile": "Dockerfile" },
                "env_file": [env_file],
                "image": image,
                "labels": { RELEASE_LABEL: release, "dev.ship.service": "svc_1" },
                "ports": [{ "target": 80 }],
            })
        };
        let a = entry("/snap/a", "rel_a", "/rel/a/env/web.env", "x:1");
        let b = entry("/snap/b", "rel_b", "/rel/b/env/web.env", "x:1");
        assert_eq!(comparable(&a), comparable(&b));
        assert_eq!(
            comparable(&a),
            json!({
                "image": "x:1",
                "labels": { "dev.ship.service": "svc_1" },
                "ports": [{ "target": 80 }],
            })
        );
        let other_image = entry("/snap/a", "rel_a", "/rel/a/env/web.env", "x:2");
        assert_ne!(comparable(&a), comparable(&other_image));
        let mut other_port = a.clone();
        other_port["ports"][0]["target"] = json!(81);
        assert_ne!(comparable(&a), comparable(&other_port));
        assert_eq!(comparable(&Value::Null), Value::Null);
    }

    #[test]
    fn content_tags_and_the_carried_record() {
        let env = EnvironmentId::from_parts(1, 2).unwrap();
        let image = |id: &str, content: &str| ImageInfo {
            id: format!("sha256:{}", id.repeat(32)),
            content: content.to_owned(),
            exposed: Vec::new(),
            volumes: Vec::new(),
            labels: None,
        };
        let tag = content_tag(env, "web", &image("ab", "{}"));
        // The SHA-256 of `{}`.
        let hex = "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
        assert_eq!(tag, format!("{}-web:{hex}", compose_project_name(&env)));
        assert!(ship_docker::argv::is_image_reference(&tag), "{tag}");
        // Another id of the same content has the same tag; other content
        // has another (f-065).
        assert_eq!(content_tag(env, "web", &image("cd", "{}")), tag);
        assert_ne!(content_tag(env, "web", &image("ab", "{\"a\":1}")), tag);

        let state = tempfile::tempdir().unwrap();
        let r1 = ReleaseId::from_parts(1, 1).unwrap();
        let r2 = ReleaseId::from_parts(1, 2).unwrap();
        // No file (a release from before it): every service carries r2.
        assert_eq!(Carried::read(state.path(), r2), Carried::new(r2));
        let dir = release_dir(state.path(), r2);
        fs::create_dir_all(&dir).unwrap();
        let kept = Carried::with_kept(r2, [("db".to_owned(), r1)].into());
        kept.write(&dir).unwrap();
        let read = Carried::read(state.path(), r2);
        assert_eq!(read, kept);
        assert_eq!((read.of("db"), read.of("web")), (r1, r2));
        assert_eq!(read.release(), r2);
        // Malformed: nothing kept.
        fs::write(dir.join(CONTAINERS_FILE), r#"{"kept":{"db":"nope"}}"#).unwrap();
        assert_eq!(Carried::read(state.path(), r2), Carried::new(r2));
        fs::write(dir.join(CONTAINERS_FILE), "[").unwrap();
        assert_eq!(Carried::read(state.path(), r2), Carried::new(r2));
    }

    #[test]
    fn the_fingerprint_follows_the_configuration_not_the_ids() {
        let a = shape();
        let mut b = shape();
        b.image = "ship_env_x-web:rel_z".to_owned();
        b.context = "/elsewhere".to_owned();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert!(a.fingerprint().starts_with("sha256:"));
        assert_eq!(a.fingerprint().len(), "sha256:".len() + 64);
        b.publish = Some((
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            PortMapping {
                host: 1,
                container: 1,
                protocol: Protocol::Tcp,
            },
        ));
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    fn names(paths: &[&str]) -> Vec<(String, String)> {
        let paths: Vec<String> = paths.iter().map(|s| (*s).to_owned()).collect();
        volume_mounts(&paths)
            .into_iter()
            .map(|m| (m.path, m.name))
            .collect()
    }

    fn name_of(mounts: &[(String, String)], path: &str) -> String {
        mounts.iter().find(|(p, _)| p == path).unwrap().1.clone()
    }

    #[test]
    fn volumes_are_named_after_their_paths() {
        let all = names(&[
            "/var/lib/data",
            "/data",
            "/DATA",
            "/",
            "/a",
            "/var/lib/data/",
        ]);
        let readable: Vec<&str> = all
            .iter()
            .map(|(_, n)| n.rsplit_once('-').unwrap().0)
            .collect();
        assert_eq!(
            readable,
            [
                "var-lib-data",
                "data",
                "data",
                "volume",
                "a",
                "var-lib-data"
            ]
        );
        for (_, n) in &all {
            let hex = n.rsplit_once('-').unwrap().1;
            assert_eq!(hex.len(), 12, "{n}");
            assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()), "{n}");
        }
        // Paths that fold to the same words still get their own volume.
        let distinct: BTreeSet<&String> = all.iter().map(|(_, n)| n).collect();
        assert_eq!(distinct.len(), all.len());
    }

    #[test]
    fn a_volume_keeps_its_name_as_colliding_paths_come_and_go() {
        // Release 1 has /data; release 2 adds /DATA (before it, and after
        // it); release 3 drops /data. /data and /DATA each keep one name.
        let r1 = names(&["/data"]);
        let r2 = names(&["/DATA", "/data"]);
        let r2b = names(&["/data", "/DATA"]);
        let r3 = names(&["/DATA"]);
        let data = name_of(&r1, "/data");
        assert_eq!(name_of(&r2, "/data"), data);
        assert_eq!(name_of(&r2b, "/data"), data);
        let upper = name_of(&r2, "/DATA");
        assert_ne!(upper, data);
        assert_eq!(name_of(&r2b, "/DATA"), upper);
        assert_eq!(name_of(&r3, "/DATA"), upper);
    }

    #[test]
    fn port_conflicts_are_told_apart() {
        let status = std::process::Command::new("false").status().unwrap();
        let failed = |detail: &str| DockerError::Failed {
            command: "compose up",
            status,
            detail: detail.to_owned(),
        };
        let at = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080));
        let e = up_failure(
            failed("Bind for 127.0.0.1:8080 failed: port is already allocated"),
            at,
        );
        assert_eq!(e.code, ErrorCode::PortConflict);
        assert!(
            e.message.starts_with("127.0.0.1:8080 is already in use"),
            "{}",
            e.message
        );
        assert_eq!(
            up_failure(failed("no such image"), at).code,
            ErrorCode::DeployFailed
        );
        assert_eq!(
            up_failure(DockerError::Unreachable("x".to_owned()), at).code,
            ErrorCode::DockerUnavailable
        );
    }

    #[test]
    fn a_held_port_is_a_conflict() {
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = held.local_addr().unwrap();
        let mapping = PortMapping {
            host: endpoint.port(),
            container: 80,
            protocol: Protocol::Tcp,
        };
        assert_eq!(
            probe(endpoint, mapping).unwrap_err().code,
            ErrorCode::PortConflict
        );
        drop(held);
        // The port is free again, though a kernel may take a moment to
        // release it.
        let mut again = probe(endpoint, mapping);
        for _ in 0..50 {
            if again.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            again = probe(endpoint, mapping);
        }
        assert!(again.is_ok(), "{again:?}");
        let unspecified = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), endpoint.port());
        assert!(probe(unspecified, mapping).is_ok());
        // TEST-NET-1 is never an address of the host.
        let foreign = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 8080);
        assert_eq!(
            probe(foreign, mapping).unwrap_err().code,
            ErrorCode::DeployFailed
        );
    }
}
