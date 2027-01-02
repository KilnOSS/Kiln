//! Turn a validated Compose subset into deterministic `container` commands.
//!
//! Every resource gets the project label, every container also gets its
//! service label, published ports are loopback-only, and services are ordered
//! by `depends_on` with cycles rejected. Planning is pure apart from staging a
//! relative bind mount through the existing read-only share mechanism, which
//! keeps arbitrary host paths out of the runtime argv.

use super::model::{
    ComposeFile, Condition, Dependency, Healthcheck, Service, VolumeRef, LABEL_PROJECT,
    LABEL_SERVICE,
};
use crate::providers::share;
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub name: String,
    pub external: bool,
    pub internal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePlan {
    pub service: String,
    pub name: String,
    pub image: String,
    /// Optional `container build ...` argv when the service declares `build:`.
    pub build: Option<Vec<String>>,
    /// Dependency names, kept for the backward-compatible config output.
    pub depends_on: Vec<String>,
    pub dependencies: Vec<Dependency>,
    pub healthcheck: Option<Healthcheck>,
    pub ports: Vec<u16>,
    pub create: Vec<String>,
    pub stop_grace: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub project: String,
    pub config_hash: String,
    pub networks: Vec<Resource>,
    pub volumes: Vec<Resource>,
    /// Services in start order.
    pub services: Vec<ServicePlan>,
}

impl Plan {
    pub fn network_create(&self, resource: &Resource) -> Vec<String> {
        let mut args = vec![
            "network".to_owned(),
            "create".to_owned(),
            "--label".to_owned(),
            format!("{LABEL_PROJECT}={}", self.project),
        ];
        if resource.internal {
            args.push("--internal".to_owned());
        }
        args.push(resource.name.clone());
        args
    }

    pub fn volume_create(&self, resource: &Resource) -> Vec<String> {
        vec![
            "volume".to_owned(),
            "create".to_owned(),
            "--label".to_owned(),
            format!("{LABEL_PROJECT}={}", self.project),
            resource.name.clone(),
        ]
    }

    pub fn start(&self, service: &ServicePlan) -> Vec<String> {
        vec!["start".to_owned(), service.name.clone()]
    }
}

pub fn build(file: &ComposeFile, project: &str, compose_dir: &Path, home: &Path) -> Result<Plan> {
    let mut network_names: BTreeMap<String, String> = BTreeMap::new();
    let mut networks: Vec<Resource> = Vec::new();
    for (key, spec) in &file.networks {
        let name = match &spec.name {
            Some(name) => name.clone(),
            None if spec.external => key.clone(),
            None => format!("{project}_{key}"),
        };
        validate_resource_name(&name)?;
        network_names.insert(key.clone(), name.clone());
        networks.push(Resource {
            name,
            external: spec.external,
            internal: spec.internal,
        });
    }
    let needs_default = file
        .services
        .iter()
        .any(|(_, service)| service.networks.is_empty());
    if needs_default && !network_names.contains_key("default") {
        let name = format!("{project}_default");
        validate_resource_name(&name)?;
        network_names.insert("default".to_owned(), name.clone());
        networks.push(Resource {
            name,
            external: false,
            internal: false,
        });
    }

    let mut volume_names: BTreeMap<String, String> = BTreeMap::new();
    let mut volumes: Vec<Resource> = Vec::new();
    for (key, spec) in &file.volumes {
        let name = match &spec.name {
            Some(name) => name.clone(),
            None if spec.external => key.clone(),
            None => format!("{project}_{key}"),
        };
        validate_resource_name(&name)?;
        volume_names.insert(key.clone(), name.clone());
        volumes.push(Resource {
            name,
            external: spec.external,
            internal: false,
        });
    }
    // A service may name an undeclared volume; Compose creates it with the
    // project prefix, so record it exactly like a declared one.
    for (_, service) in &file.services {
        for volume in &service.volumes {
            if let VolumeRef::Named { source, .. } = volume {
                if !volume_names.contains_key(source) {
                    let name = format!("{project}_{source}");
                    validate_resource_name(&name)?;
                    volume_names.insert(source.clone(), name.clone());
                    volumes.push(Resource {
                        name,
                        external: false,
                        internal: false,
                    });
                }
            }
        }
    }

    let order = order_services(&file.services)?;
    let by_name: BTreeMap<&str, &Service> = file
        .services
        .iter()
        .map(|(name, service)| (name.as_str(), service))
        .collect();
    let mut services = Vec::new();
    let mut host_ports = BTreeSet::new();
    let mut context = BuildContext {
        project,
        compose_dir,
        home,
        network_names: &network_names,
        volume_names: &volume_names,
        host_ports: &mut host_ports,
    };
    for name in order {
        let service = by_name
            .get(name.as_str())
            .with_context(|| format!("Unknown service {name}"))?;
        services.push(build_service(&name, service, &mut context)?);
    }

    let mut plan = Plan {
        project: project.to_owned(),
        config_hash: String::new(),
        networks,
        volumes,
        services,
    };
    plan.config_hash = hash(&plan);
    Ok(plan)
}

struct BuildContext<'a> {
    project: &'a str,
    compose_dir: &'a Path,
    home: &'a Path,
    network_names: &'a BTreeMap<String, String>,
    volume_names: &'a BTreeMap<String, String>,
    host_ports: &'a mut BTreeSet<u16>,
}

fn build_service(
    service_name: &str,
    service: &Service,
    context: &mut BuildContext<'_>,
) -> Result<ServicePlan> {
    let BuildContext {
        project,
        compose_dir,
        home,
        network_names,
        volume_names,
        host_ports,
    } = context;
    let name = match &service.container_name {
        Some(name) => validate_container_name(name)?,
        None => validate_container_name(&format!("{project}-{service_name}-1"))?,
    };

    let networks: Vec<&String> = if service.networks.is_empty() {
        vec![network_names
            .get("default")
            .context("No default network was planned")?]
    } else {
        let mut out = Vec::new();
        for network in &service.networks {
            out.push(network_names.get(network).with_context(|| {
                format!("Service {service_name} uses undefined network {network}")
            })?);
        }
        out
    };
    ensure!(
        networks.len() <= 1,
        "Service {service_name} joins more than one network; Apple Container supports one network per container"
    );

    let mut create = vec!["create".to_owned(), "--name".to_owned(), name.clone()];
    create.extend([
        "--label".to_owned(),
        format!("{LABEL_PROJECT}={project}"),
        "--label".to_owned(),
        format!("{LABEL_SERVICE}={service_name}"),
    ]);
    for network in &networks {
        create.extend(["--network".to_owned(), (*network).clone()]);
    }

    let mut published = Vec::new();
    for port in &service.ports {
        ensure!(
            host_ports.insert(port.host),
            "Host port {} is published twice in this project",
            port.host
        );
        published.push(port.host);
        create.extend([
            "-p".to_owned(),
            format!("127.0.0.1:{}:{}", port.host, port.container),
        ]);
    }

    let mut environment = Vec::new();
    for file in &service.env_file {
        let values = read_env_file(compose_dir, file)?;
        for (key, value) in values {
            set_env(&mut environment, key, value);
        }
    }
    for (key, value) in &service.environment {
        set_env(&mut environment, key.clone(), value.clone());
    }
    for (key, value) in environment {
        create.extend(["-e".to_owned(), format!("{key}={value}")]);
    }

    for volume in &service.volumes {
        create.extend([
            "--mount".to_owned(),
            mount(volume, compose_dir, home, volume_names)?,
        ]);
    }

    if let Some(dir) = &service.working_dir {
        create.extend(["-w".to_owned(), dir.clone()]);
    }
    if let Some(user) = &service.user {
        create.extend(["--user".to_owned(), user.clone()]);
    }
    for cap in &service.cap_add {
        create.extend(["--cap-add".to_owned(), cap.clone()]);
    }
    for cap in &service.cap_drop {
        create.extend(["--cap-drop".to_owned(), cap.clone()]);
    }
    if service.read_only {
        create.push("--read-only".to_owned());
    }
    if service.init {
        create.push("--init".to_owned());
    }
    for tmpfs in &service.tmpfs {
        create.extend(["--tmpfs".to_owned(), tmpfs.clone()]);
    }
    for dns in &service.dns {
        create.extend(["--dns".to_owned(), dns.clone()]);
    }
    if let Some(entrypoint) = &service.entrypoint {
        create.extend(["--entrypoint".to_owned(), entrypoint.clone()]);
    }
    for (key, value) in &service.labels {
        ensure!(
            key != LABEL_PROJECT && key != LABEL_SERVICE,
            "Service {service_name} cannot override the {key} label"
        );
        create.extend(["--label".to_owned(), format!("{key}={value}")]);
    }
    let image = if service.image.is_empty() {
        format!("{project}-{service_name}:latest")
    } else {
        service.image.clone()
    };
    let build = service.build.as_ref().map(|cfg| {
        let mut argv = vec!["build".to_owned(), "-t".to_owned(), image.clone()];
        let ctx_path = Path::new(&cfg.context);
        let resolved_ctx = if ctx_path.is_absolute() {
            ctx_path.to_path_buf()
        } else {
            compose_dir.join(ctx_path)
        };
        if let Some(df) = &cfg.dockerfile {
            let df_path = Path::new(df);
            let resolved_df = if df_path.is_absolute() {
                df_path.to_path_buf()
            } else {
                resolved_ctx.join(df_path)
            };
            argv.extend(["-f".to_owned(), resolved_df.to_string_lossy().into_owned()]);
        }
        argv.push(resolved_ctx.to_string_lossy().into_owned());
        argv
    });
    create.push(crate::engine::model::target(&image)?.to_owned());
    create.extend(service.command.iter().cloned());

    Ok(ServicePlan {
        service: service_name.to_owned(),
        name,
        image,
        build,
        depends_on: service
            .depends_on
            .iter()
            .map(|dependency| dependency.service.clone())
            .collect(),
        dependencies: service.depends_on.clone(),
        healthcheck: service.healthcheck.clone(),
        ports: published,
        create,
        stop_grace: service.stop_grace,
    })
}

fn mount(
    volume: &VolumeRef,
    compose_dir: &Path,
    home: &Path,
    volume_names: &BTreeMap<String, String>,
) -> Result<String> {
    match volume {
        VolumeRef::Named {
            source,
            target,
            readonly,
        } => {
            let name = volume_names
                .get(source)
                .with_context(|| format!("Unknown volume {source}"))?;
            Ok(format!(
                "type=volume,source={name},target={target}{}",
                if *readonly { ",readonly" } else { "" }
            ))
        }
        VolumeRef::Bind {
            source,
            target,
            readonly,
        } => {
            let path = Path::new(source);
            let resolved: PathBuf = if path.is_absolute() {
                path.to_path_buf()
            } else {
                compose_dir.join(path)
            };
            let text = resolved
                .to_str()
                .context("A bind mount path is not valid UTF-8")?;
            let canonical = share::validate_source(text, home)?;
            let mounted = if path.is_absolute() {
                canonical
            } else {
                // Relative paths are staged into Kiln's managed share root so
                // a project cannot point the runtime at an arbitrary host path.
                share::stage_in(canonical.to_str().context("Invalid share path")?, home)?
            };
            let source = mounted
                .to_str()
                .context("A staged mount path is not valid UTF-8")?;
            Ok(format!(
                "type=bind,source={source},target={target}{}",
                if *readonly { ",readonly" } else { "" }
            ))
        }
    }
}

fn read_env_file(compose_dir: &Path, file: &str) -> Result<Vec<(String, String)>> {
    let path = Path::new(file);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        compose_dir.join(path)
    };
    let metadata = fs::symlink_metadata(&resolved)
        .with_context(|| format!("Could not read env file {}", resolved.display()))?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Env file {} must be a regular file",
        resolved.display()
    );
    let text = fs::read_to_string(&resolved)
        .with_context(|| format!("Could not read env file {}", resolved.display()))?;
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .with_context(|| format!("{}:{}: write KEY=VALUE", resolved.display(), index + 1))?;
        ensure!(
            !key.is_empty() && !key.contains(['\n', '\r', '\0']),
            "{}:{}: invalid environment name",
            resolved.display(),
            index + 1
        );
        out.push((key.to_owned(), value.to_owned()));
    }
    Ok(out)
}

fn set_env(env: &mut Vec<(String, String)>, key: String, value: String) {
    if let Some(entry) = env.iter_mut().find(|(existing, _)| existing == &key) {
        entry.1 = value;
    } else {
        env.push((key, value));
    }
}

fn order_services(services: &[(String, Service)]) -> Result<Vec<String>> {
    let by_name: BTreeMap<&str, &Service> = services
        .iter()
        .map(|(name, service)| (name.as_str(), service))
        .collect();
    for (name, service) in services {
        for dependency in &service.depends_on {
            let target = by_name.get(dependency.service.as_str()).with_context(|| {
                format!(
                    "Service {name} depends on unknown service {}",
                    dependency.service
                )
            })?;
            if dependency.condition == Condition::Healthy {
                match &target.healthcheck {
                    None => bail!(
                        "Service {name} depends on {} with condition service_healthy, but {} has no healthcheck",
                        dependency.service, dependency.service
                    ),
                    Some(check) if !check.enabled() => bail!(
                        "Service {name} depends on {} with condition service_healthy, but {} disables its healthcheck",
                        dependency.service, dependency.service
                    ),
                    Some(_) => {}
                }
            }
        }
    }
    let mut remaining: Vec<&(String, Service)> = services.iter().collect();
    let mut order = Vec::new();
    // Membership mirror of `order` so the readiness check is a set lookup
    // instead of a linear scan of every service ordered so far.
    let mut ordered: BTreeSet<&str> = BTreeSet::new();
    while !remaining.is_empty() {
        let mut next = Vec::new();
        let mut progressed = false;
        for entry in remaining {
            if entry
                .1
                .depends_on
                .iter()
                .all(|dependency| ordered.contains(dependency.service.as_str()))
            {
                order.push(entry.0.clone());
                ordered.insert(entry.0.as_str());
                progressed = true;
            } else {
                next.push(entry);
            }
        }
        remaining = next;
        if !progressed {
            let names: Vec<&str> = remaining.iter().map(|(name, _)| name.as_str()).collect();
            bail!("Dependency cycle among services: {}", names.join(", "));
        }
    }
    Ok(order)
}

fn validate_resource_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "A resource name is empty");
    ensure!(name.len() <= 255, "The resource name {name:?} is too long");
    ensure!(
        !name.starts_with('-'),
        "The resource name {name:?} starts with '-'"
    );
    ensure!(
        !name.contains(['/', ':', ',', '\n', '\r', '\0']) && !name.chars().any(char::is_whitespace),
        "The resource name {name:?} contains an invalid character"
    );
    Ok(())
}

fn validate_container_name(name: &str) -> Result<String> {
    let name = crate::engine::model::target(name)?;
    ensure!(!name.contains(':'), "A container name must not contain ':'");
    ensure!(name.len() <= 63, "The container name {name:?} is too long");
    Ok(name.to_owned())
}

fn hash(plan: &Plan) -> String {
    let mut material = String::new();
    let _ = writeln!(material, "project={}", plan.project);
    for resource in &plan.networks {
        let _ = writeln!(
            material,
            "network={} external={} internal={}",
            resource.name, resource.external, resource.internal
        );
    }
    for resource in &plan.volumes {
        let _ = writeln!(
            material,
            "volume={} external={}",
            resource.name, resource.external
        );
    }
    for service in &plan.services {
        let _ = writeln!(
            material,
            "service={} name={} deps={:?} health={:?}",
            service.service, service.name, service.dependencies, service.healthcheck
        );
        for arg in &service.create {
            let _ = writeln!(material, "arg={arg}");
        }
    }
    let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in material.as_bytes() {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{digest:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::apple_compose::{model, yaml};
    use std::{
        env,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_home(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "kiln-apple-compose-{}-{label}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn compose(text: &str) -> ComposeFile {
        let node = yaml::parse(text).unwrap();
        model::parse(&node).unwrap()
    }

    fn find<'a>(plan: &'a Plan, service: &str) -> &'a ServicePlan {
        plan.services
            .iter()
            .find(|entry| entry.service == service)
            .unwrap()
    }

    #[test]
    fn labels_ports_and_order() {
        let home = temp_home("order");
        let file = compose(
            "\
services:
  web:
    image: nginx
    depends_on: [db]
    ports: [\"8080:80\"]
  db:
    image: postgres
",
        );
        let plan = build(&file, "demo", &home, &home).unwrap();
        let names: Vec<&str> = plan.services.iter().map(|s| s.service.as_str()).collect();
        assert_eq!(names, ["db", "web"]);
        let web = find(&plan, "web");
        assert_eq!(web.name, "demo-web-1");
        assert_eq!(web.ports, [8080]);
        assert!(web
            .create
            .windows(2)
            .any(|pair| pair == ["-p", "127.0.0.1:8080:80"]));
        assert!(web
            .create
            .windows(2)
            .any(|pair| pair == ["--label", "com.docker.compose.project=demo"]));
        assert!(web
            .create
            .windows(2)
            .any(|pair| pair == ["--label", "com.docker.compose.service=web"]));
        assert!(web
            .create
            .windows(2)
            .any(|pair| pair == ["--network", "demo_default"]));
        assert_eq!(plan.networks.len(), 1);
        assert_eq!(plan.networks[0].name, "demo_default");
        assert!(!web.create.iter().any(|arg| arg == "--rosetta"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn named_volumes_and_relative_binds_are_planned() {
        let home = temp_home("volumes");
        let project = home.join("project");
        fs::create_dir_all(project.join("site")).unwrap();
        fs::write(project.join("site/index.html"), "hi").unwrap();
        let file = compose(
            "\
services:
  web:
    image: nginx
    volumes:
      - ./site:/site
      - data:/data:ro
      - cache:/cache
volumes:
  data:
",
        );
        let plan = build(&file, "demo", &project, &home).unwrap();
        let web = find(&plan, "web");
        let mounts: Vec<&String> = web
            .create
            .windows(2)
            .filter(|pair| pair[0] == "--mount")
            .map(|pair| &pair[1])
            .collect();
        assert_eq!(mounts.len(), 3);
        assert!(mounts[0].starts_with("type=bind,source="));
        assert!(mounts[0].ends_with(",target=/site,readonly"));
        assert!(mounts[0].contains(".kiln/shares/"));
        assert_eq!(
            mounts[1],
            "type=volume,source=demo_data,target=/data,readonly"
        );
        assert_eq!(mounts[2], "type=volume,source=demo_cache,target=/cache");
        let volume_names: Vec<&str> = plan.volumes.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(volume_names, ["demo_data", "demo_cache"]);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn network_and_volume_commands_carry_the_project_label() {
        let home = temp_home("commands");
        let file = compose(
            "\
services:
  web:
    image: nginx
    networks: [front]
networks:
  front:
    internal: true
volumes:
  data:
",
        );
        let plan = build(&file, "demo", &home, &home).unwrap();
        let network = &plan.networks[0];
        assert_eq!(
            plan.network_create(network),
            [
                "network",
                "create",
                "--label",
                "com.docker.compose.project=demo",
                "--internal",
                "demo_front"
            ]
        );
        let volume = &plan.volumes[0];
        assert_eq!(
            plan.volume_create(volume),
            [
                "volume",
                "create",
                "--label",
                "com.docker.compose.project=demo",
                "demo_data"
            ]
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn external_resources_are_never_created() {
        let home = temp_home("external");
        let file = compose(
            "\
services:
  web:
    image: nginx
    networks: [existing]
volumes: {}
networks:
  existing:
    external: true
    name: shared-net
",
        );
        let plan = build(&file, "demo", &home, &home).unwrap();
        assert!(plan.networks[0].external);
        assert_eq!(plan.networks[0].name, "shared-net");
        assert!(plan.services[0]
            .create
            .windows(2)
            .any(|pair| pair == ["--network", "shared-net"]));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn cycles_and_duplicate_ports_are_errors() {
        let home = temp_home("errors");
        let cycle = compose(
            "\
services:
  a:
    image: alpine
    depends_on: [b]
  b:
    image: alpine
    depends_on: [a]
",
        );
        let error = build(&cycle, "demo", &home, &home).unwrap_err();
        assert!(format!("{error:#}").contains("cycle"));

        let duplicate = compose(
            "\
services:
  a:
    image: alpine
    ports: [\"8080:80\"]
  b:
    image: alpine
    ports: [\"8080:81\"]
",
        );
        let error = build(&duplicate, "demo", &home, &home).unwrap_err();
        assert!(format!("{error:#}").contains("published twice"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn hash_is_stable_and_changes_with_the_plan() {
        let home = temp_home("hash");
        let one = build(
            &compose("services:\n  web:\n    image: nginx\n"),
            "demo",
            &home,
            &home,
        )
        .unwrap();
        let two = build(
            &compose("services:\n  web:\n    image: nginx\n"),
            "demo",
            &home,
            &home,
        )
        .unwrap();
        let three = build(
            &compose("services:\n  web:\n    image: nginx:1.25\n"),
            "demo",
            &home,
            &home,
        )
        .unwrap();
        assert_eq!(one.config_hash, two.config_hash);
        assert_ne!(one.config_hash, three.config_hash);
        assert_eq!(one.config_hash.len(), 16);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn healthy_edges_keep_the_topological_order() {
        let home = temp_home("healthy-order");
        let file = compose(
            "\
services:
  api:
    image: alpine
    depends_on:
      web:
        condition: service_healthy
  web:
    image: alpine
    depends_on:
      db:
        condition: service_started
    healthcheck:
      test: [\"CMD\", \"true\"]
  db:
    image: alpine
    healthcheck:
      test: [\"CMD\", \"true\"]
",
        );
        let plan = build(&file, "demo", &home, &home).unwrap();
        let names: Vec<&str> = plan.services.iter().map(|s| s.service.as_str()).collect();
        assert_eq!(names, ["db", "web", "api"]);
        assert_eq!(
            find(&plan, "api").dependencies[0].condition,
            Condition::Healthy
        );
        assert!(find(&plan, "db").healthcheck.as_ref().unwrap().enabled());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn healthy_dependencies_need_an_enabled_healthcheck() {
        let home = temp_home("healthy-errors");
        for (text, needle) in [
            (
                "\
services:
  web:
    image: alpine
    depends_on:
      db:
        condition: service_healthy
  db:
    image: alpine
",
                "has no healthcheck",
            ),
            (
                "\
services:
  web:
    image: alpine
    depends_on:
      db:
        condition: service_healthy
  db:
    image: alpine
    healthcheck:
      test: [\"NONE\"]
",
                "disables its healthcheck",
            ),
        ] {
            let error = build(&compose(text), "demo", &home, &home).unwrap_err();
            assert!(format!("{error:#}").contains(needle), "{error:#}");
        }
        // A cycle is still a cycle regardless of the condition.
        let cycle = compose(
            "\
services:
  a:
    image: alpine
    depends_on:
      b:
        condition: service_healthy
  b:
    image: alpine
    healthcheck:
      test: [\"CMD\", \"true\"]
    depends_on: [a]
",
        );
        let error = build(&cycle, "demo", &home, &home).unwrap_err();
        assert!(format!("{error:#}").contains("cycle"), "{error:#}");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn env_files_merge_with_environment_winning() {
        let home = temp_home("env");
        let project = home.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("web.env"), "A=file\nB=file\n").unwrap();
        let file = compose(
            "\
services:
  web:
    image: nginx
    env_file: [web.env]
    environment:
      B: explicit
",
        );
        let plan = build(&file, "demo", &project, &home).unwrap();
        let env: Vec<&String> = plan.services[0]
            .create
            .windows(2)
            .filter(|pair| pair[0] == "-e")
            .map(|pair| &pair[1])
            .collect();
        assert_eq!(env, ["A=file", "B=explicit"]);
        let _ = fs::remove_dir_all(&home);
    }
}
