//! Compose operations on one environment's project.
//!
//! Every mutating operation first checks that each container and network
//! already in the Compose project carries Ship's labels for its
//! environment, and refuses otherwise (ADR-0001 rule 5). Every object it
//! creates is labelled through the override from [`labels_override`].
//!
//! `compose config` output is sensitive: interpolation can expand
//! credentials into it (ADR-0008 rule 7). It lives only in a
//! [`ComposeConfig`], which never prints its content, and this crate logs
//! nothing.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde_json::{Map, Value, json};
use ship_core::{EnvironmentId, ProjectId, ReleaseId, SecretValue, ServiceId};

use crate::argv::{self, Argv, ComposeFiles, ComposeProject, LogOptions, UpOptions};
use crate::error::DockerError;
use crate::inspect::{inspect_json, label_map, parse_ids, parse_inspect};
use crate::labels::{Selector, ShipLabels};
use crate::runner::Runner;
use crate::stream::{Line, stream};
use tokio::sync::mpsc;

/// The canonical, interpolated Compose model of a project
/// (`compose config --format json`).
///
/// Sensitive: `Debug` prints nothing of it and there is no `Display`. The
/// content is reachable only through [`ComposeConfig::expose`].
#[derive(Clone)]
pub struct ComposeConfig {
    json: Value,
}

impl ComposeConfig {
    /// Parses `compose config --format json` output. A parse error names
    /// the position only, never the content.
    pub fn parse(bytes: &[u8]) -> Result<ComposeConfig, DockerError> {
        let json: Value = serde_json::from_slice(bytes).map_err(|e| {
            DockerError::Malformed(format!(
                "compose config: not JSON at line {} column {}",
                e.line(),
                e.column()
            ))
        })?;
        if !json.is_object() {
            return Err(DockerError::Malformed(
                "compose config: not a JSON object".to_owned(),
            ));
        }
        Ok(ComposeConfig { json })
    }

    /// The model itself. Every call site is a place interpolated values
    /// may leave this type; keep them few and never log what they read.
    pub fn expose(&self) -> &Value {
        &self.json
    }

    /// The service names, sorted.
    pub fn service_names(&self) -> Vec<String> {
        self.section("services").keys().cloned().collect()
    }

    fn section(&self, key: &str) -> Map<String, Value> {
        self.json
            .get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }
}

impl fmt::Debug for ComposeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ComposeConfig({})", ship_core::secret::REDACTED)
    }
}

/// The labels a deployment gives everything it creates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployLabels {
    pub project: ProjectId,
    pub environment: EnvironmentId,
    /// The release being deployed: on the containers of every service not
    /// in `kept`.
    pub release: ReleaseId,
    /// The Ship service id of every Compose service in the file.
    pub services: BTreeMap<String, ServiceId>,
    /// The release recorded on networks, volumes and built images, which
    /// the environment's releases share. Keep it the release that first
    /// created them: Compose treats a volume whose labels changed as
    /// diverged and asks to recreate it, which would lose its data, and an
    /// image labelled with each new release would be a new image every time
    /// (fix-0013).
    pub shared_release: ReleaseId,
    /// Services whose containers keep the release they already carry,
    /// because their definition is unchanged: a label that stays the same
    /// leaves Compose nothing to recreate (fix-0013).
    pub kept: BTreeMap<String, ReleaseId>,
}

/// A Compose override that adds Ship's four labels to every service's
/// containers and built image, and to every network and volume the project
/// creates (external ones are not created, so not labelled). It changes
/// nothing else (ADR-0008 rules 4 and 5).
///
/// JSON, which Compose reads as YAML. Holds names from the file and ids,
/// no interpolated value, so it is not sensitive. Every service must have
/// an id in `labels.services`.
pub fn labels_override(
    config: &ComposeConfig,
    labels: &DeployLabels,
) -> Result<String, DockerError> {
    let mut services = Map::new();
    for (name, service) in config.section("services") {
        let id = labels.services.get(&name).ok_or_else(|| {
            DockerError::InvalidArgument(format!("Compose service `{name}` has no Ship service id"))
        })?;
        let of = |release| {
            ShipLabels {
                project: labels.project,
                environment: labels.environment,
                service: Some(*id),
                release,
            }
            .to_json()
        };
        let release = labels.kept.get(&name).copied().unwrap_or(labels.release);
        let mut entry = Map::new();
        entry.insert("labels".to_owned(), of(release));
        if service.get("build").is_some_and(|b| !b.is_null()) {
            entry.insert(
                "build".to_owned(),
                json!({ "labels": of(labels.shared_release) }),
            );
        }
        services.insert(name, Value::Object(entry));
    }
    let shared = ShipLabels {
        project: labels.project,
        environment: labels.environment,
        service: None,
        release: labels.shared_release,
    }
    .to_json();
    let mut out = Map::new();
    out.insert("services".to_owned(), Value::Object(services));
    for key in ["networks", "volumes"] {
        let mut section = Map::new();
        for (name, def) in config.section(key) {
            let external = def
                .get("external")
                .is_some_and(|x| x.as_bool() == Some(true) || x.is_object());
            if !external {
                section.insert(name, json!({ "labels": shared.clone() }));
            }
        }
        if !section.is_empty() {
            out.insert(key.to_owned(), Value::Object(section));
        }
    }
    serde_json::to_string_pretty(&Value::Object(out))
        .map_err(|e| DockerError::Malformed(e.to_string()))
}

/// `compose config --format json`. On failure the stderr is held as a
/// secret, since it may quote interpolated values.
pub async fn config(
    runner: &Runner,
    project: &ComposeProject,
    files: &ComposeFiles,
) -> Result<ComposeConfig, DockerError> {
    let argv = argv::compose_config(project, files)?;
    let out = runner
        .run(argv.args())
        .await
        .map_err(DockerError::from_run)?;
    if !out.success() {
        let stderr = out.stderr_text();
        if crate::error::is_unreachable_message(&stderr) {
            return Err(DockerError::Unreachable(
                "the Engine did not answer compose config".to_owned(),
            ));
        }
        return Err(DockerError::ConfigFailed {
            status: out.status,
            stderr: SecretValue::new(stderr),
        });
    }
    ComposeConfig::parse(&out.stdout)
}

/// `compose build`, after the label check, streaming its output to `sink`.
pub async fn build<S: AsRef<str>>(
    runner: &Runner,
    project: &ComposeProject,
    files: &ComposeFiles,
    services: &[S],
    timeout: Duration,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    let argv = argv::compose_build(project, files, services)?;
    ensure_only_ours(runner, project).await?;
    run_streamed(runner, &argv, Some(timeout), sink).await
}

/// `compose up --detach --no-build`, after checking the project holds
/// nothing without Ship's labels.
pub async fn up<S: AsRef<str>>(
    runner: &Runner,
    project: &ComposeProject,
    files: &ComposeFiles,
    services: &[S],
    options: UpOptions,
    timeout: Duration,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    let argv = argv::compose_up(project, files, services, options)?;
    ensure_only_ours(runner, project).await?;
    run_streamed(runner, &argv, Some(timeout), sink).await
}

/// `compose stop`, after the label check.
pub async fn stop<S: AsRef<str>>(
    runner: &Runner,
    project: &ComposeProject,
    services: &[S],
    timeout: Duration,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    let argv = argv::compose_stop(project, services)?;
    ensure_only_ours(runner, project).await?;
    run_streamed(runner, &argv, Some(timeout), sink).await
}

/// `compose start`, after the label check.
pub async fn start<S: AsRef<str>>(
    runner: &Runner,
    project: &ComposeProject,
    services: &[S],
    timeout: Duration,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    let argv = argv::compose_start(project, services)?;
    ensure_only_ours(runner, project).await?;
    run_streamed(runner, &argv, Some(timeout), sink).await
}

/// `compose restart`, after the label check.
pub async fn restart<S: AsRef<str>>(
    runner: &Runner,
    project: &ComposeProject,
    services: &[S],
    timeout: Duration,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    let argv = argv::compose_restart(project, services)?;
    ensure_only_ours(runner, project).await?;
    run_streamed(runner, &argv, Some(timeout), sink).await
}

/// `compose down` without volumes, after the label check. Containers and
/// networks go; every volume stays.
pub async fn down(
    runner: &Runner,
    project: &ComposeProject,
    timeout: Duration,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    let argv = argv::compose_down(project)?;
    ensure_only_ours(runner, project).await?;
    run_streamed(runner, &argv, Some(timeout), sink).await
}

/// The logs of the project's containers of `services` (every service when
/// empty), streaming each line to `sink` as `<service>-<n>  | <line>`, with
/// what the container wrote to stdout and to stderr kept apart.
///
/// `compose logs` merges a container's two streams into its own stdout, so
/// this reads each of Ship's containers (selected by its labels, as
/// [`crate::containers`] does) with `container logs`, all at once. With
/// `follow` and no `timeout` it runs until the future is dropped, which
/// stops every reader. The first reader that fails ends the call.
pub async fn logs<S: AsRef<str>>(
    runner: &Runner,
    project: &ComposeProject,
    services: &[S],
    options: LogOptions,
    timeout: Option<Duration>,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    if let Some(bad) = services
        .iter()
        .map(AsRef::as_ref)
        .find(|s| !argv::is_service_name(s))
    {
        return Err(DockerError::InvalidArgument(format!(
            "`{bad}` is not a Compose service name"
        )));
    }
    let mut ours = crate::containers(runner, &Selector::environment(project.environment())).await?;
    ours.retain(|c| {
        services.is_empty()
            || c.compose_service
                .as_deref()
                .is_some_and(|name| services.iter().any(|s| s.as_ref() == name))
    });
    ours.sort_by(|a, b| a.name.cmp(&b.name));
    let mut readers = Vec::with_capacity(ours.len());
    for c in &ours {
        let prefix = c
            .name
            .strip_prefix(project.name())
            .and_then(|n| n.strip_prefix('-'))
            .unwrap_or(&c.name)
            .to_owned();
        readers.push((prefix, argv::container_logs(&c.id, options)?));
    }

    enum Event {
        Line(Line),
        Failed(DockerError),
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let mut tasks = AbortOnDrop(Vec::with_capacity(readers.len()));
    for (prefix, argv) in readers {
        let runner = runner.clone();
        let tx = tx.clone();
        tasks.0.push(tokio::spawn(async move {
            let mut each = |l: Line| {
                let _ = tx.send(Event::Line(Line {
                    stream: l.stream,
                    text: format!("{prefix}  | {}", l.text),
                }));
            };
            if let Err(e) = run_streamed(&runner, &argv, timeout, &mut each).await {
                let _ = tx.send(Event::Failed(e));
            }
        }));
    }
    drop(tx);
    while let Some(event) = rx.recv().await {
        match event {
            Event::Line(line) => sink(line),
            // Dropping `tasks` stops the other readers.
            Event::Failed(e) => return Err(e),
        }
    }
    Ok(())
}

/// Aborts its tasks when dropped; an aborted reader's process group is
/// killed by the streaming run's own guard.
struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// `compose ps --all --quiet`, keeping only the containers that carry
/// Ship's labels for the project's environment (checked with `container
/// inspect`): the full id of each. A container without them is never
/// returned.
pub async fn ps(runner: &Runner, project: &ComposeProject) -> Result<Vec<String>, DockerError> {
    let all = ids(runner, &argv::compose_ps(project)?).await?;
    if all.is_empty() {
        return Ok(all);
    }
    let json = inspect_json(runner, &argv::container_inspect(&all)?).await?;
    let ours = parse_inspect(&json, &Selector::environment(project.environment()))?;
    Ok(ours.into_iter().map(|c| c.id).collect())
}

/// Refuses with [`DockerError::Foreign`] when the Compose project holds a
/// container or network without Ship's labels for its environment.
pub async fn ensure_only_ours(
    runner: &Runner,
    project: &ComposeProject,
) -> Result<(), DockerError> {
    let environment = project.environment();
    let containers = ids(runner, &argv::project_container_ids(project)?).await?;
    if !containers.is_empty() {
        let json = inspect_json(runner, &argv::container_inspect(&containers)?).await?;
        check_ours(&json, environment, "container", "/Config/Labels", true)?;
    }
    let networks = ids(runner, &argv::project_network_ids(project)?).await?;
    if !networks.is_empty() {
        let json = inspect_json(runner, &argv::network_inspect(&networks)?).await?;
        check_ours(&json, environment, "network", "/Labels", false)?;
    }
    Ok(())
}

/// Runs an argv that prints object ids, one per line.
async fn ids(runner: &Runner, argv: &Argv) -> Result<Vec<String>, DockerError> {
    let out = runner
        .run(argv.args())
        .await
        .map_err(DockerError::from_run)?;
    if !out.success() {
        return Err(DockerError::from_exit(
            argv.command(),
            out.status,
            &out.stderr_text(),
        ));
    }
    parse_ids(&out.stdout_text())
}

/// Checks every object in inspect output carries Ship's labels for
/// `environment` (and a service, when `needs_service`).
pub(crate) fn check_ours(
    json: &[u8],
    environment: EnvironmentId,
    kind: &'static str,
    labels_at: &str,
    needs_service: bool,
) -> Result<(), DockerError> {
    let items: Vec<Value> = serde_json::from_slice(json)
        .map_err(|e| DockerError::Malformed(format!("{kind} inspect: {e}")))?;
    for item in &items {
        let ours = ShipLabels::parse(&label_map(item.pointer(labels_at))).is_some_and(|l| {
            l.environment == environment && (!needs_service || l.service.is_some())
        });
        if !ours {
            let id = item
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .chars()
                .take(64)
                .collect();
            return Err(DockerError::Foreign { kind, id });
        }
    }
    Ok(())
}

async fn run_streamed(
    runner: &Runner,
    argv: &Argv,
    timeout: Option<Duration>,
    sink: &mut (dyn FnMut(Line) + Send),
) -> Result<(), DockerError> {
    let done = stream(runner, argv.args(), timeout, sink)
        .await
        .map_err(DockerError::from_run)?;
    if done.status.success() {
        Ok(())
    } else {
        Err(DockerError::from_exit(
            argv.command(),
            done.status,
            &done.stderr_tail,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::tests::ids;

    fn deploy_labels() -> DeployLabels {
        let (p, e, s, r) = ids();
        DeployLabels {
            project: p,
            environment: e,
            release: r,
            services: [
                ("web".to_owned(), s),
                ("db".to_owned(), ServiceId::from_parts(7, 7).unwrap()),
            ]
            .into(),
            shared_release: ReleaseId::from_parts(1, 1).unwrap(),
            kept: BTreeMap::new(),
        }
    }

    fn canonical() -> ComposeConfig {
        ComposeConfig::parse(
            json!({
                "name": "ship_x",
                "services": {
                    "web": {
                        "build": { "context": "/snap", "dockerfile": "Dockerfile" },
                        "environment": { "PASSWORD": "hunter2" },
                        "networks": { "default": null, "back": null },
                    },
                    "db": { "image": "postgres:16", "volumes": [] },
                },
                "networks": {
                    "default": { "name": "ship_x_default" },
                    "back": { "name": "ship_x_back" },
                    "outside": { "name": "outside", "external": true },
                },
                "volumes": {
                    "data": { "name": "ship_x_data" },
                    "shared": { "name": "shared", "external": true },
                },
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn override_labels_everything_created() {
        let labels = deploy_labels();
        let text = labels_override(&canonical(), &labels).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let svc_at = |name: &str, release: ReleaseId| {
            let id = labels.services[name];
            json!({
                "dev.ship.project": labels.project.to_string(),
                "dev.ship.environment": labels.environment.to_string(),
                "dev.ship.service": id.to_string(),
                "dev.ship.release": release.to_string(),
            })
        };
        let svc = |name: &str| svc_at(name, labels.release);
        let shared = json!({
            "dev.ship.project": labels.project.to_string(),
            "dev.ship.environment": labels.environment.to_string(),
            "dev.ship.service": "",
            "dev.ship.release": labels.shared_release.to_string(),
        });
        assert_eq!(
            v,
            json!({
                "services": {
                    "web": {
                        "labels": svc("web"),
                        "build": { "labels": svc_at("web", labels.shared_release) },
                    },
                    "db": { "labels": svc("db") },
                },
                "networks": {
                    "default": { "labels": shared },
                    "back": { "labels": shared },
                },
                "volumes": {
                    "data": { "labels": shared },
                },
            })
        );
    }

    #[test]
    fn a_kept_service_keeps_its_release_and_images_the_shared_one() {
        let mut labels = deploy_labels();
        let earlier = ReleaseId::from_parts(5, 5).unwrap();
        labels.kept.insert("db".to_owned(), earlier);
        let v: Value =
            serde_json::from_str(&labels_override(&canonical(), &labels).unwrap()).unwrap();
        let release = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap().to_owned();
        assert_eq!(
            release("/services/db/labels/dev.ship.release"),
            earlier.to_string()
        );
        assert_eq!(
            release("/services/web/labels/dev.ship.release"),
            labels.release.to_string()
        );
        assert_eq!(
            release("/services/web/build/labels/dev.ship.release"),
            labels.shared_release.to_string()
        );
    }

    #[test]
    fn override_needs_every_service_id() {
        let mut labels = deploy_labels();
        labels.services.remove("db");
        assert!(matches!(
            labels_override(&canonical(), &labels),
            Err(DockerError::InvalidArgument(_))
        ));
    }

    #[test]
    fn config_never_prints_its_content() {
        let c = canonical();
        assert!(!format!("{c:?}").contains("hunter2"));
        assert_eq!(c.service_names(), ["db", "web"]);
        let err = ComposeConfig::parse(b"{\"password\": hunter2}").unwrap_err();
        assert!(!err.to_string().contains("hunter2"), "{err}");
        assert!(ComposeConfig::parse(b"[]").is_err());
    }

    #[test]
    fn foreign_objects_are_refused() {
        let (p, e, s, r) = ids();
        let ours = json!({
            "Id": "aaaaaaaaaaaa",
            "Config": { "Labels": {
                "dev.ship.project": p.to_string(),
                "dev.ship.environment": e.to_string(),
                "dev.ship.service": s.to_string(),
                "dev.ship.release": r.to_string(),
            }},
        });
        let foreign = json!({
            "Id": "bbbbbbbbbbbb",
            "Config": { "Labels": { "com.docker.compose.project": "ship_x" } },
        });
        let doc = |items: Vec<Value>| Value::Array(items).to_string().into_bytes();
        assert!(
            check_ours(
                &doc(vec![ours.clone()]),
                e,
                "container",
                "/Config/Labels",
                true
            )
            .is_ok()
        );
        match check_ours(
            &doc(vec![ours.clone(), foreign]),
            e,
            "container",
            "/Config/Labels",
            true,
        ) {
            Err(DockerError::Foreign { kind, id }) => {
                assert_eq!(kind, "container");
                assert_eq!(id, "bbbbbbbbbbbb");
            }
            other => panic!("{other:?}"),
        }
        let other_env = EnvironmentId::from_parts(3, 3).unwrap();
        assert!(
            check_ours(
                &doc(vec![ours.clone()]),
                other_env,
                "container",
                "/Config/Labels",
                true
            )
            .is_err()
        );

        let network = json!({
            "Id": "cccccccccccc",
            "Labels": {
                "dev.ship.project": p.to_string(),
                "dev.ship.environment": e.to_string(),
                "dev.ship.service": "",
                "dev.ship.release": r.to_string(),
            },
        });
        assert!(check_ours(&doc(vec![network.clone()]), e, "network", "/Labels", false).is_ok());
        // A container must name its service.
        let mut shared_container = ours;
        shared_container["Config"]["Labels"]["dev.ship.service"] = json!("");
        assert!(
            check_ours(
                &doc(vec![shared_container]),
                e,
                "container",
                "/Config/Labels",
                true
            )
            .is_err()
        );
    }
}
