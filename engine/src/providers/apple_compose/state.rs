//! Authoritative per-project state under `~/.kiln/compose`.
//!
//! The file is the record of what this project created. Cleanup only ever
//! touches entries read from it, never a prefix scan of the runtime. The
//! directory is `0700` and the file `0600`, written to a temporary file in the
//! same directory and renamed into place so a crash never leaves half JSON.

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub const VERSION: u64 = 2;
pub const STATUSES: &[&str] = &["created", "running", "stopped", "missing"];
pub const HEALTH_STATUSES: &[&str] = &["starting", "healthy", "unhealthy"];

static TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub name: String,
    pub external: bool,
    pub created: bool,
}

/// The last recorded result of one health gate. Probe output is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub status: String,
    pub attempts: u32,
    pub last_exit: u32,
    pub checked_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub service: String,
    pub name: String,
    pub id: String,
    pub status: String,
    pub stop_grace: Option<u32>,
    pub health: Option<Health>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub project: String,
    pub config_hash: String,
    pub networks: Vec<Resource>,
    pub volumes: Vec<Resource>,
    pub containers: Vec<Container>,
}

impl State {
    pub fn new(project: &str, config_hash: &str) -> Self {
        Self {
            project: project.to_owned(),
            config_hash: config_hash.to_owned(),
            networks: Vec::new(),
            volumes: Vec::new(),
            containers: Vec::new(),
        }
    }
}

pub fn dir(home: &Path) -> PathBuf {
    home.join(".kiln").join("compose")
}

pub fn path(home: &Path, project: &str) -> Result<PathBuf> {
    super::validate_project(project)?;
    Ok(dir(home).join(format!("{project}.json")))
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name.contains(['/', ':', ',', '\n', '\r', '\0'])
        && !name.chars().any(char::is_whitespace)
}

fn hex_hash(text: &str) -> bool {
    text.len() == 16 && text.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn load(home: &Path, project: &str) -> Result<Option<State>> {
    let path = path(home, project)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Could not read {}", path.display()))
        }
    };
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Compose state {} must be a regular file",
        path.display()
    );
    let text =
        fs::read_to_string(&path).with_context(|| format!("Could not read {}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("Compose state {} is not valid JSON", path.display()))?;
    let state = parse_state(&value, project)
        .with_context(|| format!("Invalid Compose state {}", path.display()))?;
    Ok(Some(state))
}

fn parse_state(value: &Value, project: &str) -> Result<State> {
    let object = value.as_object().context("State must be a JSON object")?;
    for key in object.keys() {
        ensure!(
            matches!(
                key.as_str(),
                "version" | "project" | "configHash" | "networks" | "volumes" | "containers"
            ),
            "Unknown state field {key}"
        );
    }
    let version = object
        .get("version")
        .and_then(Value::as_u64)
        .context("State has no version")?;
    // Version 1 predates health; it loads unchanged and is saved as 2.
    ensure!(
        version == 1 || version == VERSION,
        "Unsupported state version"
    );
    let stored_project = object
        .get("project")
        .and_then(Value::as_str)
        .context("State has no project")?;
    ensure!(
        stored_project == project,
        "State belongs to another project"
    );
    super::validate_project(stored_project)?;
    let config_hash = object
        .get("configHash")
        .and_then(Value::as_str)
        .context("State has no config hash")?;
    ensure!(hex_hash(config_hash), "Invalid config hash in state");
    let networks = resources(object.get("networks"), "networks")?;
    let volumes = resources(object.get("volumes"), "volumes")?;
    let containers = containers(object.get("containers"))?;
    Ok(State {
        project: stored_project.to_owned(),
        config_hash: config_hash.to_owned(),
        networks,
        volumes,
        containers,
    })
}

fn resources(value: Option<&Value>, label: &str) -> Result<Vec<Resource>> {
    let array = value
        .context("State is missing a field")?
        .as_array()
        .with_context(|| format!("State {label} must be an array"))?;
    let mut out: Vec<Resource> = Vec::new();
    for entry in array {
        let object = entry
            .as_object()
            .with_context(|| format!("Each {label} entry must be an object"))?;
        for key in object.keys() {
            ensure!(
                matches!(key.as_str(), "name" | "external" | "created"),
                "Unknown {label} field {key}"
            );
        }
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .context("Resource has no name")?;
        ensure!(safe_name(name), "Unsafe resource name {name:?}");
        ensure!(
            !out.iter().any(|existing| existing.name == name),
            "Duplicate resource name {name}"
        );
        let external = object
            .get("external")
            .and_then(Value::as_bool)
            .context("Resource has no external flag")?;
        let created = object
            .get("created")
            .and_then(Value::as_bool)
            .context("Resource has no created flag")?;
        ensure!(
            !(external && created),
            "An external resource cannot be recorded as created"
        );
        out.push(Resource {
            name: name.to_owned(),
            external,
            created,
        });
    }
    Ok(out)
}

fn containers(value: Option<&Value>) -> Result<Vec<Container>> {
    let array = value
        .context("State is missing a field")?
        .as_array()
        .context("State containers must be an array")?;
    let mut out: Vec<Container> = Vec::new();
    for entry in array {
        let object = entry
            .as_object()
            .context("Each container entry must be an object")?;
        for key in object.keys() {
            ensure!(
                matches!(
                    key.as_str(),
                    "service" | "name" | "id" | "status" | "stopGrace" | "health"
                ),
                "Unknown container field {key}"
            );
        }
        let service = object
            .get("service")
            .and_then(Value::as_str)
            .context("Container has no service")?;
        super::model::validate_key(service, "service")?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .context("Container has no name")?;
        ensure!(safe_name(name), "Unsafe container name {name:?}");
        ensure!(
            !out.iter().any(|existing| existing.name == name),
            "Duplicate container name {name}"
        );
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .context("Container has no id")?;
        ensure!(!id.contains(['\n', '\r', '\0']), "Invalid container id");
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .context("Container has no status")?;
        ensure!(
            STATUSES.contains(&status),
            "Unknown container status {status:?}"
        );
        let stop_grace = match object.get("stopGrace") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let seconds = value.as_u64().context("stopGrace must be a number")?;
                ensure!(seconds <= 300, "stopGrace must be at most 300");
                Some(seconds as u32)
            }
        };
        let health = match object.get("health") {
            None | Some(Value::Null) => None,
            Some(value) => Some(health(value)?),
        };
        out.push(Container {
            service: service.to_owned(),
            name: name.to_owned(),
            id: id.to_owned(),
            status: status.to_owned(),
            stop_grace,
            health,
        });
    }
    Ok(out)
}

fn health(value: &Value) -> Result<Health> {
    let object = value.as_object().context("health must be an object")?;
    for key in object.keys() {
        ensure!(
            matches!(
                key.as_str(),
                "status" | "attempts" | "lastExit" | "checkedAt"
            ),
            "Unknown health field {key}"
        );
    }
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .context("Health has no status")?;
    ensure!(
        HEALTH_STATUSES.contains(&status),
        "Unknown health status {status:?}"
    );
    let attempts = object
        .get("attempts")
        .and_then(Value::as_u64)
        .context("Health has no attempts")?;
    ensure!(attempts <= 100, "Health attempts must be at most 100");
    let last_exit = object
        .get("lastExit")
        .and_then(Value::as_u64)
        .context("Health has no last exit")?;
    ensure!(last_exit <= 255, "Health lastExit must be at most 255");
    let checked_at = object
        .get("checkedAt")
        .and_then(Value::as_u64)
        .context("Health has no check time")?;
    Ok(Health {
        status: status.to_owned(),
        attempts: attempts as u32,
        last_exit: last_exit as u32,
        checked_at,
    })
}

fn container_json(container: &Container) -> Value {
    let mut entry = json!({
        "service": container.service,
        "name": container.name,
        "id": container.id,
        "status": container.status,
        "stopGrace": container.stop_grace,
    });
    if let Some(health) = &container.health {
        entry["health"] = json!({
            "status": health.status,
            "attempts": health.attempts,
            "lastExit": health.last_exit,
            "checkedAt": health.checked_at,
        });
    }
    entry
}

fn resource_json(resource: &Resource) -> Value {
    json!({
        "name": resource.name,
        "external": resource.external,
        "created": resource.created,
    })
}

pub fn save(home: &Path, state: &State) -> Result<()> {
    let path = path(home, &state.project)?;
    let directory = path.parent().context("State path has no directory")?;
    fs::create_dir_all(directory)?;
    crate::providers::vm::restrict(directory, 0o700)?;
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            !metadata.file_type().is_symlink(),
            "Refusing to replace the symlink {}",
            path.display()
        );
    }
    let value = json!({
        "version": VERSION,
        "project": state.project,
        "configHash": state.config_hash,
        "networks": state.networks.iter().map(resource_json).collect::<Vec<_>>(),
        "volumes": state.volumes.iter().map(resource_json).collect::<Vec<_>>(),
        "containers": state.containers.iter().map(container_json).collect::<Vec<_>>(),
    });
    let text = serde_json::to_vec_pretty(&value)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = directory.join(format!(
        ".tmp-{}-{nanos}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .with_context(|| format!("Could not create {}", temp.display()))?;
        file.write_all(&text)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &path)?;
        crate::providers::vm::restrict(&path, 0o600)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn remove(home: &Path, project: &str) -> Result<()> {
    let path = path(home, project)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                !metadata.file_type().is_symlink(),
                "Refusing to remove the symlink {}",
                path.display()
            );
            fs::remove_file(&path)
                .with_context(|| format!("Could not remove {}", path.display()))?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Could not read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, os::unix::fs::PermissionsExt};

    fn temp_home(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "kiln-compose-state-{}-{label}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn sample() -> State {
        let mut state = State::new("demo", "0123456789abcdef");
        state.networks.push(Resource {
            name: "demo_default".into(),
            external: false,
            created: true,
        });
        state.volumes.push(Resource {
            name: "demo_data".into(),
            external: false,
            created: true,
        });
        state.containers.push(Container {
            service: "web".into(),
            name: "demo-web-1".into(),
            id: "abc123".into(),
            status: "running".into(),
            stop_grace: Some(10),
            health: Some(Health {
                status: "healthy".into(),
                attempts: 0,
                last_exit: 0,
                checked_at: 1_766_512_345,
            }),
        });
        state
    }

    #[test]
    fn roundtrips_with_owner_only_permissions() {
        let home = temp_home("roundtrip");
        let state = sample();
        save(&home, &state).unwrap();
        assert_eq!(load(&home, "demo").unwrap(), Some(state));
        let directory = dir(&home);
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let file = path(&home, "demo").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // No temporary files are left behind.
        let leftovers: Vec<_> = fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        remove(&home, "demo").unwrap();
        assert_eq!(load(&home, "demo").unwrap(), None);
        // A second remove is a no-op.
        remove(&home, "demo").unwrap();
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn rejects_traversal_and_bad_projects() {
        let home = temp_home("projects");
        for bad in ["", ".", "..", "../x", "a/b", "a b", "-x", &"x".repeat(64)] {
            assert!(path(&home, bad).is_err(), "{bad:?}");
        }
        assert!(path(&home, "demo").unwrap().ends_with("demo.json"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn rejects_malformed_state() {
        let home = temp_home("malformed");
        let file = path(&home, "demo").unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let valid = json!({
            "version": 1,
            "project": "demo",
            "configHash": "0123456789abcdef",
            "networks": [],
            "volumes": [],
            "containers": []
        });
        let cases = [
            ("not json".to_owned(), "not valid JSON".to_owned()),
            (
                serde_json::to_string(&json!({"version": 3, "project": "demo", "configHash": "0123456789abcdef", "networks": [], "volumes": [], "containers": []})).unwrap(),
                "version".to_owned(),
            ),
            (
                serde_json::to_string(&json!({"version": 1, "project": "other", "configHash": "0123456789abcdef", "networks": [], "volumes": [], "containers": []})).unwrap(),
                "another project".to_owned(),
            ),
            (
                serde_json::to_string(&json!({"version": 1, "project": "demo", "configHash": "xyz", "networks": [], "volumes": [], "containers": []})).unwrap(),
                "config hash".to_owned(),
            ),
            (
                serde_json::to_string(&json!({"version": 1, "project": "demo", "configHash": "0123456789abcdef", "networks": [{"name": "../escape", "external": false, "created": true}], "volumes": [], "containers": []})).unwrap(),
                "Unsafe".to_owned(),
            ),
            (
                serde_json::to_string(&json!({"version": 1, "project": "demo", "configHash": "0123456789abcdef", "networks": [], "volumes": [], "containers": [{"service": "web", "name": "demo-web-1", "id": "", "status": "exploded", "stopGrace": null}]})).unwrap(),
                "status".to_owned(),
            ),
            (
                serde_json::to_string(&json!({"version": 1, "project": "demo", "configHash": "0123456789abcdef", "networks": [{"name": "n", "external": true, "created": true}], "volumes": [], "containers": []})).unwrap(),
                "external".to_owned(),
            ),
            (
                serde_json::to_string(&json!({"version": 1, "project": "demo", "configHash": "0123456789abcdef", "networks": [], "volumes": [], "containers": [], "extra": 1})).unwrap(),
                "Unknown state field".to_owned(),
            ),
        ];
        for (text, needle) in cases {
            fs::write(&file, text).unwrap();
            let error = load(&home, "demo").unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(&needle), "{needle:?} => {message}");
        }
        // Sanity: the baseline value still parses.
        fs::write(&file, serde_json::to_string(&valid).unwrap()).unwrap();
        assert!(load(&home, "demo").unwrap().is_some());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_v1_file_loads_without_health_and_saves_as_v2() {
        let home = temp_home("upgrade");
        let file = path(&home, "demo").unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let v1 = json!({"version": 1, "project": "demo", "configHash": "0123456789abcdef", "networks": [], "volumes": [], "containers": [{"service": "web", "name": "demo-web-1", "id": "abc", "status": "running", "stopGrace": null}]});
        fs::write(&file, serde_json::to_string(&v1).unwrap()).unwrap();
        let state = load(&home, "demo").unwrap().unwrap();
        assert_eq!(state.containers[0].health, None);
        save(&home, &state).unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["version"], 2);
        assert!(saved["containers"][0].get("health").is_none());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn rejects_bad_health() {
        let home = temp_home("health");
        let file = path(&home, "demo").unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let base = |health: Value| json!({"version": 2, "project": "demo", "configHash": "0123456789abcdef", "networks": [], "volumes": [], "containers": [{"service": "web", "name": "demo-web-1", "id": "abc", "status": "running", "stopGrace": null, "health": health}]});
        for (health, needle) in [
            (
                json!({"status": "exploded", "attempts": 0, "lastExit": 0, "checkedAt": 0}),
                "status",
            ),
            (
                json!({"status": "healthy", "attempts": 101, "lastExit": 0, "checkedAt": 0}),
                "attempts",
            ),
            (
                json!({"status": "healthy", "attempts": 0, "lastExit": 256, "checkedAt": 0}),
                "lastExit",
            ),
            (
                json!({"status": "healthy", "attempts": 0, "lastExit": 0, "checkedAt": 0, "extra": 1}),
                "Unknown health field",
            ),
        ] {
            fs::write(&file, serde_json::to_string(&base(health)).unwrap()).unwrap();
            let error = load(&home, "demo").unwrap_err();
            assert!(format!("{error:#}").contains(needle), "{needle}: {error:#}");
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn never_follows_a_symlink() {
        let home = temp_home("symlink");
        let file = path(&home, "demo").unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let target = home.join("elsewhere.json");
        fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        assert!(load(&home, "demo").is_err());
        assert!(save(&home, &sample()).is_err());
        assert!(remove(&home, "demo").is_err());
        assert!(target.exists());
        let _ = fs::remove_dir_all(&home);
    }
}
