//! Runtime execution for devcontainers: image pull/build, Docker port
//! forwarding ledger management, detached container launch, and
//! `postCreateCommand` execution.

use super::{
    config::{discover_config, load_config_text, parse_config_text, validate_env_key},
    fields::FeatureId,
    plan::{build_plan, Plan},
    Provider, MAX_ENV_VALUE_BYTES,
};
use crate::{
    engine::output::{capture, checked, checked_tail},
    providers::{
        build, command, command_mounted, forward, inspect_command, remove_command, share, vm,
    },
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Caps for fetched/staged feature content. Features are small install
/// scripts plus metadata; anything beyond this is not a Kiln feature.
const MAX_FEATURE_BLOB_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FEATURE_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FEATURE_FILES: usize = 2048;
const FEATURE_FETCH_TIMEOUT_SECS: &str = "120";

fn runtime_checked(docker: bool, label: &str, args: &[String]) -> Result<String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = command(docker, &refs)?;
    checked(&mut cmd)
        .with_context(|| format!("{} {label}", if docker { "docker" } else { "container" }))
}

fn runtime_pull(docker: bool, image: &str) -> Result<String> {
    let args = ["image".to_owned(), "pull".to_owned(), image.to_owned()];
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = command(docker, &refs)?;
    checked_tail(&mut cmd)
        .with_context(|| format!("{} image pull", if docker { "docker" } else { "container" }))
}

/// Whether the provider already has the image. A failed probe (including a
/// missing binary) is treated as "not present" and the pull reports the real
/// error.
fn image_present(docker: bool, image: &str) -> bool {
    let args = ["image", "inspect", image];
    let Ok(mut cmd) = command(docker, &args) else {
        return false;
    };
    match capture(&mut cmd, Duration::from_secs(30)) {
        Ok(captured) => captured.code == Some(0),
        Err(_) => false,
    }
}

/// Build one image through the existing provider machinery (Apple
/// `container build` locally, or the Docker VM's tar-streamed build).
fn build_image(plan: &Plan, tag: &str, context: &Path, dockerfile: &Path) -> Result<()> {
    if plan.provider.docker() {
        build::run(
            tag,
            &context.display().to_string(),
            Some(&dockerfile.display().to_string()),
        )
        .context("docker build (Docker VM)")?;
    } else {
        let argv = crate::providers::apple::build_command(
            tag,
            &context.display().to_string(),
            Some(&dockerfile.display().to_string()),
        )?;
        runtime_checked(false, "build (Apple Container)", &argv)?;
    }
    Ok(())
}

/// Owner-only staging directory for feature folders plus the generated
/// Dockerfile, removed on every exit path. It lives in the system temp
/// dir, not `~/.kiln`, because the Docker build machinery refuses
/// `~/.kiln` as a build context.
struct FeatureStage {
    dir: PathBuf,
}

impl Drop for FeatureStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn feature_stage() -> Result<FeatureStage> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!(
        "kiln-devcontainer-features-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)
        .with_context(|| format!("Could not create feature staging {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    Ok(FeatureStage { dir })
}

/// Copy one feature folder into staging, regular files and directories
/// only. Symlinks are refused (they vary by checkout and could point a
/// later file write outside staging), and cumulative size/count caps
/// keep a hostile or accidental tree bounded. `budget` is
/// `(files_copied, bytes_copied)` across all features.
fn copy_feature_tree(source: &Path, dest: &Path, budget: &mut (usize, u64)) -> Result<()> {
    let mut pending: Vec<PathBuf> = vec![source.to_path_buf()];
    let mut dests: Vec<PathBuf> = vec![dest.to_path_buf()];
    fs::create_dir_all(dest)
        .with_context(|| format!("Could not create feature folder {}", dest.display()))?;
    while let (Some(dir), Some(out_dir)) = (pending.pop(), dests.pop()) {
        let entries = fs::read_dir(&dir)
            .with_context(|| format!("Could not read feature folder {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            let target = out_dir.join(entry.file_name());
            if metadata.file_type().is_symlink() {
                bail!(
                    "Feature folder contains a symlink ({}) which Kiln does not stage; copy the real file instead",
                    path.display()
                );
            } else if metadata.is_dir() {
                fs::create_dir_all(&target).with_context(|| {
                    format!("Could not create feature folder {}", target.display())
                })?;
                pending.push(path);
                dests.push(target);
            } else if metadata.is_file() {
                budget.0 += 1;
                budget.1 = budget.1.saturating_add(metadata.len());
                ensure!(
                    budget.0 <= MAX_FEATURE_FILES,
                    "Features contain more than {MAX_FEATURE_FILES} files; refusing to stage them"
                );
                ensure!(
                    budget.1 <= MAX_FEATURE_TOTAL_BYTES,
                    "Features are larger than {} MiB; refusing to stage them",
                    MAX_FEATURE_TOTAL_BYTES / (1024 * 1024)
                );
                fs::copy(&path, &target)
                    .with_context(|| format!("Could not stage feature file {}", path.display()))?;
            } else {
                bail!(
                    "Feature folder contains a non-regular file ({}) which Kiln does not stage",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Register Docker forwards for every published port. Any failure rolls the
/// QMP listeners and ledger rows back, so a half-registered devcontainer
/// never leaves a stray listener behind.
pub(super) fn register_docker_ports(plan: &Plan, root: &Path) -> Result<()> {
    if plan.ports.is_empty() {
        return Ok(());
    }
    let original_ledger = forward::load(root);
    let mut ledger = original_ledger.clone();
    let mut added: Vec<u16> = Vec::new();
    let rollback = |added: &[u16]| {
        for host in added {
            let _ = forward::remove_forward(*host);
        }
        let _ = forward::save(root, &original_ledger);
    };
    for (host, guest) in &plan.ports {
        let step = (|| -> Result<()> {
            forward::validate_ports(*host, *guest)?;
            forward::ensure_host_port(*host)?;
            forward::allocate(&ledger, *host, *guest, &plan.container)?;
            forward::add_forward(*host, *guest)?;
            Ok(())
        })();
        if let Err(error) = step {
            rollback(&added);
            return Err(error);
        }
        added.push(*host);
        ledger.push(forward::Forward {
            container: plan.container.clone(),
            container_id: String::new(),
            host_port: *host,
            guest_port: *guest,
        });
    }
    if let Err(error) = forward::save(root, &ledger) {
        rollback(&added);
        return Err(error);
    }
    Ok(())
}

pub(super) fn rollback_docker_ports(plan: &Plan, root: &Path) {
    for (host, _) in &plan.ports {
        let _ = forward::remove_forward(*host);
    }
    let mut ledger = forward::load(root);
    ledger.retain(|entry| entry.container != plan.container);
    let _ = forward::save(root, &ledger);
}

pub(super) fn record_docker_container_id(plan: &Plan, root: &Path, output: &str) -> Result<()> {
    if plan.ports.is_empty() {
        return Ok(());
    }
    let id = output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    let mut ledger = forward::load(root);
    for entry in ledger
        .iter_mut()
        .filter(|entry| entry.container == plan.container)
    {
        entry.container_id = id.clone();
    }
    forward::save(root, &ledger)
}

/// Percent-encode a registry auth query value (realm/service/scope).
fn pct_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// One bounded `curl` request. The Mac always ships curl, and Kiln owns
/// no HTTP client dependency; registries are reached over HTTPS only,
/// bodies land in caller-owned temp files (never stdout), and the
/// response status is returned for the caller to interpret (401 leads
/// to the bearer-token retry). Tokens travel in headers, never URLs.
fn curl_request(
    url: &str,
    token: Option<&str>,
    accept: Option<&str>,
    follow: bool,
    max_filesize: Option<u64>,
    body_path: &Path,
    headers_path: &Path,
) -> Result<u16> {
    ensure!(
        url.starts_with("https://"),
        "Refusing to fetch a feature over a non-HTTPS URL"
    );
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--max-time", FEATURE_FETCH_TIMEOUT_SECS]);
    if follow {
        cmd.arg("-L");
    }
    if let Some(cap) = max_filesize {
        cmd.args(["--max-filesize", &cap.to_string()]);
    }
    cmd.args(["-o"])
        .arg(body_path)
        .args(["-D"])
        .arg(headers_path);
    cmd.args(["-w", "%{http_code}"]);
    if let Some(token) = token {
        cmd.args(["-H", &format!("Authorization: Bearer {token}")]);
    }
    if let Some(accept) = accept {
        cmd.args(["-H", &format!("Accept: {accept}")]);
    }
    cmd.arg(url);
    let output = cmd
        .output()
        .with_context(|| format!("Could not run curl to fetch {url}"))?;
    ensure!(
        output.status.success(),
        "curl failed fetching a feature artifact: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim()
        .parse::<u16>()
        .with_context(|| "curl did not report an HTTP status for a feature artifact")
}

/// Extract one `WWW-Authenticate: Bearer realm="...",service="...",scope="..."`
/// parameter. Registry challenges are simple comma-separated quoted
/// pairs; anything unparseable yields `None` and the caller reports the
/// HTTP status instead of guessing.
fn challenge_param(headers: &str, name: &str) -> Option<String> {
    let line = headers.lines().find(|line| {
        line.split(':')
            .next()
            .is_some_and(|key| key.trim().eq_ignore_ascii_case("www-authenticate"))
    })?;
    let needle = format!("{name}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn registry_token(headers_path: &Path, body_path: &Path, dest_label: &str) -> Result<String> {
    let headers = fs::read_to_string(headers_path)
        .with_context(|| format!("Could not read the registry challenge for {dest_label}"))?;
    let realm = challenge_param(&headers, "realm")
        .with_context(|| format!("Registry did not offer a bearer challenge for {dest_label}"))?;
    ensure!(
        realm.starts_with("https://"),
        "Refusing a non-HTTPS registry auth realm for {dest_label}"
    );
    let mut url = realm;
    let mut query: Vec<String> = Vec::new();
    if let Some(service) = challenge_param(&headers, "service") {
        query.push(format!("service={}", pct_encode(&service)));
    }
    if let Some(scope) = challenge_param(&headers, "scope") {
        query.push(format!("scope={}", pct_encode(&scope)));
    }
    if !query.is_empty() {
        url.push('?');
        url.push_str(&query.join("&"));
    }
    let status = curl_request(&url, None, None, false, None, body_path, headers_path)?;
    ensure!(
        status == 200,
        "Registry auth for {dest_label} returned HTTP {status}"
    );
    let body: Value = serde_json::from_str(
        &fs::read_to_string(body_path)
            .with_context(|| format!("Could not read the registry token for {dest_label}"))?,
    )
    .with_context(|| format!("Registry auth returned invalid JSON for {dest_label}"))?;
    let token = body
        .get("token")
        .or_else(|| body.get("access_token"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && text.len() <= 8192)
        .with_context(|| format!("Registry auth for {dest_label} returned no usable token"))?
        .to_owned();
    Ok(token)
}

/// Split a feature reference into `(api_host, repository, ref)` for the
/// OCI distribution API. A first component with a `.`/`:` (or
/// `localhost`) is a registry host; otherwise Docker Hub rules apply
/// (`registry-1.docker.io`, `library/` for single-component names).
pub(super) fn parse_oci_ref(reference: &str) -> Result<(String, String, String)> {
    let (name, reference_token) = match reference.split_once('@') {
        Some((name, digest)) => {
            ensure!(
                digest.strip_prefix("sha256:").is_some_and(|hex| {
                    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                }),
                "Invalid digest in feature reference {reference:?}"
            );
            (name.to_owned(), digest.to_owned())
        }
        None => {
            let last_slash = reference.rfind('/').unwrap_or(0);
            match reference[last_slash..].split_once(':') {
                Some((_, tag)) if !tag.is_empty() => {
                    let cut = last_slash + reference[last_slash..].find(':').unwrap();
                    (reference[..cut].to_owned(), reference[cut + 1..].to_owned())
                }
                _ => (reference.to_owned(), "latest".to_owned()),
            }
        }
    };
    let mut segments = name.split('/');
    let first = segments.next().unwrap_or("");
    let (api_host, repo) = if first.contains('.') || first.contains(':') || first == "localhost" {
        let rest = segments.collect::<Vec<_>>().join("/");
        ensure!(!rest.is_empty(), "Invalid feature reference {reference:?}");
        (first.to_owned(), rest)
    } else if name.contains('/') {
        ("registry-1.docker.io".to_owned(), name.clone())
    } else {
        ("registry-1.docker.io".to_owned(), format!("library/{name}"))
    };
    let api_host = if api_host == "index.docker.io" || api_host == "docker.io" {
        "registry-1.docker.io".to_owned()
    } else {
        api_host
    };
    Ok((api_host, repo, reference_token))
}

/// Fetch one registry JSON document (manifest), retrying once with a
/// bearer token after a 401 challenge. Returns the parsed JSON and the
/// token that worked (reused for the blob download).
fn registry_json(
    url: &str,
    label: &str,
    body_path: &Path,
    headers_path: &Path,
) -> Result<(Value, Option<String>)> {
    let accept =
        "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, \
                  application/vnd.docker.distribution.manifest.list.v2+json, \
                  application/vnd.docker.distribution.manifest.v2+json";
    let mut token: Option<String> = None;
    for _attempt in 0..2 {
        let status = curl_request(
            url,
            token.as_deref(),
            Some(accept),
            false,
            None,
            body_path,
            headers_path,
        )?;
        if status == 401 && token.is_none() {
            token = Some(registry_token(headers_path, body_path, label)?);
            continue;
        }
        ensure!(
            status == 200,
            "Registry returned HTTP {status} for feature {label}"
        );
        let text = fs::read_to_string(body_path)
            .with_context(|| format!("Could not read the registry reply for {label}"))?;
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("Registry returned invalid JSON for {label}"))?;
        return Ok((value, token));
    }
    bail!("Registry repeatedly returned HTTP 401 for feature {label}")
}

/// `containerEnv` declared in a feature manifest's
/// `dev.containers.metadata` annotation, validated like `containerEnv`.
pub(super) fn feature_metadata_env(manifest: &Value) -> Result<Vec<(String, String)>> {
    let Some(raw) = manifest
        .pointer("/annotations/dev.containers.metadata")
        .and_then(Value::as_str)
    else {
        return Ok(Vec::new());
    };
    let Ok(metadata) = serde_json::from_str::<Value>(raw) else {
        return Ok(Vec::new());
    };
    let Some(object) = metadata.get("containerEnv").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(object.len());
    for (key, item) in object {
        validate_env_key(key, "features")?;
        let value = match item {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => bail!("Feature metadata containerEnv {key:?} must be a string, number or boolean"),
        };
        ensure!(
            value.len() <= MAX_ENV_VALUE_BYTES && !value.contains(['\n', '\r', '\0']),
            "Invalid feature metadata containerEnv value for {key:?}"
        );
        out.push((key.clone(), value));
    }
    Ok(out)
}

/// Download a remote OCI feature artifact, verify its tar listing
/// (regular files/dirs only, no absolute/`..` names), extract it, and
/// copy it into staging under the shared caps. Returns the feature's
/// declared `containerEnv`.
fn fetch_and_stage_oci_feature(
    reference: &str,
    index: usize,
    scratch: &Path,
    dest: &Path,
    budget: &mut (usize, u64),
) -> Result<Vec<(String, String)>> {
    let (api_host, repo, ref_token) = parse_oci_ref(reference)?;
    let headers_path = scratch.join(format!("feature-{index}-headers.txt"));
    let body_path = scratch.join(format!("feature-{index}-body.json"));
    let manifest_url = format!("https://{api_host}/v2/{repo}/manifests/{ref_token}");
    let (mut manifest, mut token) =
        registry_json(&manifest_url, reference, &body_path, &headers_path)?;
    if let Some(manifests) = manifest.get("manifests").and_then(Value::as_array) {
        // Index: pick the linux/arm64 manifest (a sole entry is used
        // as-is, matching how feature publishers ship one artifact).
        let digest = manifests
            .iter()
            .find(|entry| {
                entry
                    .pointer("/platform/architecture")
                    .and_then(Value::as_str)
                    == Some("arm64")
                    && entry.pointer("/platform/os").and_then(Value::as_str) == Some("linux")
            })
            .or_else(|| manifests.first())
            .and_then(|entry| entry.get("digest"))
            .and_then(Value::as_str)
            .with_context(|| format!("Feature {reference} index has no linux/arm64 manifest"))?
            .to_owned();
        let url = format!("https://{api_host}/v2/{repo}/manifests/{digest}");
        (manifest, token) = registry_json(&url, reference, &body_path, &headers_path)?;
    }
    let feature_env = feature_metadata_env(&manifest)?;
    let layers = manifest
        .get("layers")
        .and_then(Value::as_array)
        .with_context(|| format!("Feature {reference} manifest has no layers"))?;
    ensure!(
        !layers.is_empty(),
        "Feature {reference} manifest has no layers"
    );
    let layer = layers
        .iter()
        .find(|layer| {
            layer.get("mediaType").and_then(Value::as_str)
                == Some("application/vnd.devcontainers.layer.v1+tar")
        })
        .or_else(|| layers.first())
        .with_context(|| format!("Feature {reference} manifest has no usable layer"))?;
    let media_type = layer
        .get("mediaType")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    ensure!(
        media_type == "application/vnd.devcontainers.layer.v1+tar" || layers.len() == 1,
        "Feature {reference} layer media type {media_type:?} is not a devcontainer feature artifact"
    );
    let digest = layer
        .get("digest")
        .and_then(Value::as_str)
        .with_context(|| format!("Feature {reference} layer has no digest"))?
        .to_owned();
    let blob_path = scratch.join(format!("feature-{index}.tgz"));
    let blob_url = format!("https://{api_host}/v2/{repo}/blobs/{digest}");
    for _attempt in 0..2 {
        let status = curl_request(
            &blob_url,
            token.as_deref(),
            None,
            true,
            Some(MAX_FEATURE_BLOB_BYTES),
            &blob_path,
            &headers_path,
        )?;
        if status == 401 && token.is_none() {
            token = Some(registry_token(&headers_path, &body_path, reference)?);
            continue;
        }
        ensure!(
            status == 200,
            "Registry returned HTTP {status} downloading feature {reference}"
        );
        break;
    }
    // Verify the listing before extracting anything: names must be
    // relative without `..`, and entries must be regular files or
    // directories (no links, which could redirect a later entry's
    // write outside the staging folder).
    let names_out = Command::new("/usr/bin/tar")
        .args(["-tzf"])
        .arg(&blob_path)
        .output()
        .with_context(|| format!("Could not list feature {reference} archive"))?;
    ensure!(
        names_out.status.success(),
        "Feature {reference} archive could not be listed: {}",
        String::from_utf8_lossy(&names_out.stderr).trim()
    );
    let types_out = Command::new("/usr/bin/tar")
        .args(["-tvzf"])
        .arg(&blob_path)
        .output()
        .with_context(|| format!("Could not inspect feature {reference} archive"))?;
    ensure!(
        types_out.status.success(),
        "Feature {reference} archive could not be inspected: {}",
        String::from_utf8_lossy(&types_out.stderr).trim()
    );
    let names: Vec<String> = String::from_utf8_lossy(&names_out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    let types: Vec<String> = String::from_utf8_lossy(&types_out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    ensure!(
        names.len() == types.len() && names.len() <= MAX_FEATURE_FILES,
        "Feature {reference} archive has an unexpected number of entries; refusing it"
    );
    for (name, typed) in names.iter().zip(types.iter()) {
        let kind = typed.chars().next().unwrap_or('?');
        ensure!(
            kind == '-' || kind == 'd',
            "Feature {reference} archive contains a link or special entry ({name}); refusing it"
        );
        let clean = name.trim_end_matches('/');
        ensure!(
            !clean.starts_with('/') && !clean.split('/').any(|part| part == ".."),
            "Feature {reference} archive contains an unsafe path ({name}); refusing it"
        );
    }
    let raw_dir = scratch.join(format!("feature-{index}-raw"));
    fs::create_dir_all(&raw_dir).with_context(|| {
        format!(
            "Could not create feature extraction folder {}",
            raw_dir.display()
        )
    })?;
    let extracted = Command::new("/usr/bin/tar")
        .args(["-xzf"])
        .arg(&blob_path)
        .args(["-C"])
        .arg(&raw_dir)
        .arg("--no-same-owner")
        .output()
        .with_context(|| format!("Could not extract feature {reference}"))?;
    ensure!(
        extracted.status.success(),
        "Feature {reference} archive could not be extracted: {}",
        String::from_utf8_lossy(&extracted.stderr).trim()
    );
    let _ = fs::remove_file(&blob_path);
    copy_feature_tree(&raw_dir, dest, budget)
        .with_context(|| format!("Could not stage feature {reference}"))?;
    Ok(feature_env)
}

/// Stage every feature folder under `features/<index>` in a fresh
/// staging context and collect declared `containerEnv` entries.
fn stage_features(plan: &Plan) -> Result<(FeatureStage, Vec<(String, String)>)> {
    let stage = feature_stage()?;
    let features_dir = stage.dir.join("features");
    fs::create_dir_all(&features_dir).with_context(|| {
        format!(
            "Could not create feature staging {}",
            features_dir.display()
        )
    })?;
    let mut budget = (0usize, 0u64);
    let mut feature_env: Vec<(String, String)> = Vec::new();
    for (index, feature) in plan.features.iter().enumerate() {
        let dest = features_dir.join(index.to_string());
        match &feature.id {
            FeatureId::Local(path) => {
                copy_feature_tree(path, &dest, &mut budget)
                    .with_context(|| format!("Could not stage local feature {}", path.display()))?;
            }
            FeatureId::Oci(reference) => {
                let env =
                    fetch_and_stage_oci_feature(reference, index, &stage.dir, &dest, &mut budget)?;
                feature_env.extend(env);
            }
        }
        ensure!(
            dest.join("install.sh").is_file(),
            "Feature {} has no install.sh after staging",
            feature.id.label()
        );
    }
    Ok((stage, feature_env))
}

fn load_plan(provider: Provider, input: &str) -> Result<Plan> {
    let discovered = discover_config(input)?;
    let home = vm::home()?;
    let text = load_config_text(&discovered)?;
    let config = parse_config_text(&text, &discovered)?;
    build_plan(config, &discovered, provider, &home)
}

pub(super) fn run_config(provider: Provider, input: &str) -> Result<Value> {
    let plan = load_plan(provider, input)?;
    let mut lines = vec![format!(
        "Devcontainer plan for provider {} (no runtime calls were made):",
        provider.name()
    )];
    lines.extend(plan.plan_lines());
    if provider.docker() && plan.has_bind_mounts() {
        lines.push(
            "warning: Docker bind mounts are staged into the guest at run time; a mount outside a configured live read-write share is a read-only snapshot, not a live view of the Mac folder"
                .to_owned(),
        );
    }
    Ok(plan.reply(&lines))
}

pub(super) fn run_up(provider: Provider, input: &str) -> Result<Value> {
    let plan = load_plan(provider, input)?;
    let docker = provider.docker();
    if docker {
        ensure!(
            vm::is_running(),
            "not-running: Start the Docker VM first (devcontainer provider docker was selected explicitly; Kiln does not fall back to Apple Container)"
        );
    }
    let mut lines = vec![format!(
        "Devcontainer {} via provider {}:",
        plan.container,
        provider.name()
    )];
    lines.extend(plan.plan_lines());

    // Image: pulled only when the provider does not already have it.
    // With features, the base image (built or pulled) is extended by a
    // generated-Dockerfile build over the staged feature folders, and
    // the container runs that built image instead of the base.
    if plan.has_features() {
        let base_ref = if let Some(build_plan) = &plan.build {
            let base_tag = plan.features_base_tag();
            build_image(
                &plan,
                &base_tag,
                &build_plan.context,
                &build_plan.dockerfile,
            )
            .with_context(|| {
                format!(
                    "build features base image {base_tag} (Dockerfile {})",
                    build_plan.dockerfile.display()
                )
            })?;
            lines.push(format!("built base image {base_tag}"));
            base_tag
        } else {
            let base = plan
                .base_image_ref()
                .with_context(|| {
                    format!(
                        "devcontainer {} has no base image for its features",
                        plan.container
                    )
                })?
                .to_owned();
            if image_present(docker, &base) {
                lines.push(format!("image {base} is already present; pull skipped"));
            } else {
                runtime_pull(docker, &base)?;
                lines.push(format!("pulled image {base}"));
            }
            base
        };
        let (stage, feature_env) = stage_features(&plan)?;
        for feature in &plan.features {
            lines.push(format!("staged feature {}", feature.id.label()));
        }
        let generated = stage.dir.join("Dockerfile.features");
        fs::write(
            &generated,
            plan.features_dockerfile(&base_ref, &feature_env),
        )
        .with_context(|| format!("Could not write {}", generated.display()))?;
        let final_tag = plan.features_tag();
        build_image(&plan, &final_tag, &stage.dir, &generated)
            .with_context(|| format!("build devcontainer image {final_tag} with features"))?;
        lines.push(format!(
            "built image {} with {} feature(s)",
            final_tag,
            plan.features.len()
        ));
    } else if let Some(build_plan) = &plan.build {
        build_image(
            &plan,
            &build_plan.tag,
            &build_plan.context,
            &build_plan.dockerfile,
        )?;
        lines.push(format!("built image {}", build_plan.tag));
    } else if image_present(docker, &plan.image_ref()) {
        lines.push(format!(
            "image {} is already present; pull skipped",
            plan.image_ref()
        ));
    } else {
        runtime_pull(docker, &plan.image_ref())?;
        lines.push(format!("pulled image {}", plan.image_ref()));
    }

    let root = vm::root()?;
    if docker {
        register_docker_ports(&plan, &root)?;
    }

    // Run detached with the workspace mounted at workspaceFolder. Docker
    // mounts are rewritten to staged/live guest paths by the existing share
    // machinery over the mount argv only, so no user token is reinterpreted.
    let run_result = if docker {
        let (mount_args, mounts) = share::rewrite_args(&plan.docker_mount_args(), &vm::home()?)?;
        if mounts.read_only {
            lines.push(
                "warning: at least one Docker bind mount was staged as a read-only snapshot"
                    .to_owned(),
            );
        }
        let argv = plan.docker_run_args(&mount_args);
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let built = if mounts.any() {
            command_mounted(&refs, mounts)
        } else {
            command(true, &refs)
        };
        built
            .and_then(|mut cmd| checked(&mut cmd))
            .with_context(|| format!("docker run for {}", plan.container))
    } else {
        let argv = plan.apple_run_args();
        runtime_checked(false, "run", &argv)
            .with_context(|| format!("container run for {}", plan.container))
    };
    let run_output = match run_result {
        Ok(output) => output,
        Err(error) => {
            if docker {
                rollback_docker_ports(&plan, &root);
            }
            return Err(error);
        }
    };
    let started_id = run_output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    if started_id.is_empty() {
        lines.push(format!("started container {} (detached)", plan.container));
    } else {
        lines.push(format!(
            "started container {} via {} ({started_id})",
            plan.container,
            provider.name()
        ));
    }
    if docker {
        record_docker_container_id(&plan, &root, &run_output)?;
    }

    // Lifecycle: postCreateCommand steps run in order through exec, each
    // argv element quoted separately at the SSH boundary for Docker. A
    // failure leaves the container (and any Docker forwards) running so the
    // user can inspect and fix it; nothing is auto-deleted.
    let total = plan.post_create.len();
    for (index, step) in plan.post_create.iter().enumerate() {
        let argv = plan.exec_args(step);
        runtime_checked(docker, "exec", &argv).with_context(|| {
            format!(
                "postCreateCommand step {}/{} failed via {} exec for {}; the container was left running",
                index + 1,
                total,
                provider.name(),
                plan.container
            )
        })?;
        lines.push(format!("postCreateCommand step {}/{} ok", index + 1, total));
    }

    Ok(plan.reply(&lines))
}

/// Stop argv for one container on either provider (`stop <id>`; both
/// runtimes spell it the same). Factored out so the shape is pinned by
/// a unit test independent of any live runtime.
pub(super) fn down_stop_args(container: &str) -> Vec<String> {
    vec!["stop".to_owned(), container.to_owned()]
}

/// Bring this workspace's devcontainer down: stop it if it is running,
/// then remove the container itself. Named volumes, images and
/// networks are never touched, and removal is never forced — a
/// container that refuses to stop surfaces its error instead of being
/// killed. A workspace that was never brought up (or is already down)
/// is reported as such, not as an error, so `down` is idempotent;
/// Docker port forwards are still rolled back in that case.
pub(super) fn run_down(provider: Provider, input: &str) -> Result<Value> {
    let plan = load_plan(provider, input)?;
    let docker = provider.docker();
    if docker {
        ensure!(
            vm::is_running(),
            "not-running: Start the Docker VM first (devcontainer provider docker was selected explicitly; Kiln does not fall back to Apple Container)"
        );
    }
    let root = vm::root()?;
    let mut lines = vec![format!(
        "Devcontainer down {} via provider {}:",
        plan.container,
        provider.name()
    )];
    lines.extend(plan.plan_lines());

    // Presence probe: a non-zero inspect means the deterministic
    // container name does not exist on this provider — already down.
    let (inspect_label, inspect_args) = inspect_command(docker, "container", &plan.container)?;
    let inspect_args: Vec<&str> = inspect_args.iter().map(String::as_str).collect();
    let mut inspect_cmd = command(docker, &inspect_args)
        .with_context(|| format!("{inspect_label} for {}", plan.container))?;
    let probe = capture(&mut inspect_cmd, Duration::from_secs(30))?;
    if probe.code != Some(0) {
        if docker {
            rollback_docker_ports(&plan, &root);
        }
        lines.push(format!(
            "container {} is not present on {}; nothing to stop or remove (already down)",
            plan.container,
            provider.name()
        ));
        return Ok(plan.reply(&lines));
    }

    // Stop first (a running container cannot be removed); a stop that
    // fails because the container already exited is fine — the removal
    // below is the real check and reports any remaining problem.
    let stop_args = down_stop_args(&plan.container);
    let stop_refs: Vec<&str> = stop_args.iter().map(String::as_str).collect();
    let mut stop_cmd =
        command(docker, &stop_refs).with_context(|| format!("stop for {}", plan.container))?;
    let stopped = capture(&mut stop_cmd, Duration::from_secs(120))?;
    if stopped.code == Some(0) {
        lines.push(format!("stopped container {}", plan.container));
    } else {
        let detail = stopped
            .stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("stop reported an error")
            .trim();
        lines.push(format!(
            "stop did not confirm a clean stop ({detail}); attempting removal anyway"
        ));
    }

    let (remove_label, remove_args) = remove_command(docker, "container", &plan.container)?;
    let remove_args: Vec<String> = remove_args.iter().map(|s| s.to_string()).collect();
    runtime_checked(docker, remove_label, &remove_args).with_context(|| {
        format!(
            "remove devcontainer {} via {}; volumes and images were kept",
            plan.container, remove_label
        )
    })?;
    lines.push(format!(
        "removed container {} via {}; volumes and images were kept",
        plan.container, remove_label
    ));
    if docker {
        rollback_docker_ports(&plan, &root);
        lines.push("removed Docker port forwards for this devcontainer".to_owned());
    }
    Ok(plan.reply(&lines))
}
