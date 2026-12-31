use super::{
    model::{HealthTest, Healthcheck},
    plan, state,
};
use crate::engine::output::capture;
use anyhow::{bail, Context, Result};
use std::{
    collections::BTreeSet,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Per-service cap on a health gate, also enforced at parse time.
const MAX_HEALTH_WAIT: u64 = 600;
/// Hard deadline across one `up`, however many gates it runs.
pub(super) const MAX_UP_HEALTH_WAIT: u64 = 900;

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// The argv for one probe. Nothing is interpolated from the host, and the
/// container name is already a validated argv element.
pub(super) fn probe_args(container: &str, test: &HealthTest) -> Vec<String> {
    let mut args = vec!["exec".to_owned(), container.to_owned()];
    match test {
        HealthTest::Cmd(argv) => args.extend(argv.iter().cloned()),
        HealthTest::CmdShell(text) => {
            args.push("sh".to_owned());
            args.push("-c".to_owned());
            args.push(text.clone());
        }
    }
    args
}

/// Keep progress bounded: the first three probes of each phase, then every
/// tenth, plus one final line.
pub(super) fn should_log(seen: u32) -> bool {
    seen <= 3 || seen.is_multiple_of(10)
}

pub(super) fn age(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3600)
    }
}

pub(super) fn health_cell(live: &str, recorded: Option<&state::Health>, now: u64) -> String {
    if live != "running" {
        return "-".to_owned();
    }
    match recorded {
        None => "-".to_owned(),
        Some(health) => format!(
            "{} ({} ago)",
            health.status,
            age(now.saturating_sub(health.checked_at))
        ),
    }
}

/// The last non-empty line of stderr (or stdout), stripped of control
/// characters and bounded to 200 characters.
pub(super) fn snippet(stdout: &str, stderr: &str) -> String {
    let pick = |text: &str| {
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_owned())
    };
    let raw = pick(stderr).or_else(|| pick(stdout)).unwrap_or_default();
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    if cleaned.chars().count() <= 200 {
        cleaned
    } else {
        let mut out: String = cleaned.chars().take(199).collect();
        out.push('…');
        out
    }
}

/// Services that transitively depend on `failed` and therefore never start.
pub(super) fn blocked_dependents(plan: &plan::Plan, failed: &str) -> Vec<String> {
    let mut blocked: BTreeSet<String> = BTreeSet::new();
    blocked.insert(failed.to_owned());
    loop {
        let before = blocked.len();
        for service in &plan.services {
            if blocked.contains(&service.service) {
                continue;
            }
            if service
                .dependencies
                .iter()
                .any(|dependency| blocked.contains(&dependency.service))
            {
                blocked.insert(service.service.clone());
            }
        }
        if blocked.len() == before {
            break;
        }
    }
    plan.services
        .iter()
        .filter(|service| service.service != failed && blocked.contains(&service.service))
        .map(|service| service.service.clone())
        .collect()
}

pub(super) fn blocked_sentence(dependents: &[String]) -> String {
    match dependents {
        [] => String::new(),
        [one] => format!("Service {one} was not started."),
        many => format!("Services {} were not started.", many.join(", ")),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn wait_healthy(
    plan: &plan::Plan,
    service: &plan::ServicePlan,
    check: &Healthcheck,
    current: &mut state::State,
    index: usize,
    home: &Path,
    lines: &mut Vec<String>,
    project_deadline: Instant,
) -> Result<()> {
    let test = check.test.as_ref().context("A health gate needs a test")?;
    let start = Instant::now();
    let budget = Duration::from_secs(check.budget().min(MAX_HEALTH_WAIT));
    let service_deadline = start + budget;
    let container = service.name.clone();
    let dependents = blocked_dependents(plan, &service.service);

    current.containers[index].health = Some(state::Health {
        status: "starting".to_owned(),
        attempts: 0,
        last_exit: 0,
        checked_at: now_unix(),
    });
    state::save(home, current)?;
    let start_suffix = if check.start_period > 0 {
        format!(" (start period {}s)", check.start_period)
    } else {
        String::new()
    };
    lines.push(format!(
        "health {}: starting{start_suffix}",
        service.service
    ));

    let start_period = Duration::from_secs(u64::from(check.start_period));
    let interval = Duration::from_secs(u64::from(check.interval));
    let mut failures = 0u32;
    let mut start_probes = 0u32;
    let mut last_exit = 0u32;

    loop {
        let now = Instant::now();
        if now >= service_deadline || now >= project_deadline {
            let limit = if project_deadline <= service_deadline {
                format!("the {MAX_UP_HEALTH_WAIT}s project limit")
            } else {
                format!("the {MAX_HEALTH_WAIT}s service limit")
            };
            current.containers[index].health = Some(state::Health {
                status: "unhealthy".to_owned(),
                attempts: failures,
                last_exit,
                checked_at: now_unix(),
            });
            state::save(home, current)?;
            lines.push(format!(
                "health {}: unhealthy after {}s (attempt {}/{})",
                service.service,
                start.elapsed().as_secs(),
                failures,
                check.retries
            ));
            bail!(
                "Service {} ({container}) was still not healthy at {limit} after {} attempts (last exit {last_exit}).\n{} Run down to clean up the project.",
                service.service,
                failures,
                blocked_sentence(&dependents)
            );
        }

        let probe_start = Instant::now();
        let args = probe_args(&container, test);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut command = super::super::command(false, &refs)?;
        let probe_timeout = Duration::from_secs(u64::from(check.timeout));
        let captured = capture(&mut command, probe_timeout)?;
        let elapsed = start.elapsed().as_secs();
        let timed_out = captured.timed_out;
        last_exit = if timed_out {
            124
        } else {
            captured.code.map(|code| code.max(0) as u32).unwrap_or(137)
        };

        if !timed_out && captured.code == Some(0) {
            current.containers[index].health = Some(state::Health {
                status: "healthy".to_owned(),
                attempts: 0,
                last_exit: 0,
                checked_at: now_unix(),
            });
            state::save(home, current)?;
            lines.push(format!(
                "health {}: healthy after {elapsed}s (attempt {}/{})",
                service.service,
                failures + 1,
                check.retries
            ));
            return Ok(());
        }

        if let Some(code) = captured.code {
            if !timed_out && (code == 126 || code == 127) {
                let message = format!(
                    "Service {} healthcheck could not run (exit {code}); check that the command exists in the image. {}",
                    service.service,
                    blocked_sentence(&dependents)
                );
                return Err(anyhow::anyhow!(message));
            }
        }
        let stderr = captured.stderr.to_ascii_lowercase();
        let gone = [
            "no such container",
            "not found",
            "does not exist",
            "not running",
            "is stopped",
            "already stopped",
        ]
        .iter()
        .any(|needle| stderr.contains(needle));
        if gone {
            let message = format!(
                "Service {} ({container}) stopped while waiting for its healthcheck. {}",
                service.service,
                blocked_sentence(&dependents)
            );
            return Err(anyhow::anyhow!(message));
        }

        let in_start = start.elapsed() < start_period;
        let exit = if timed_out {
            format!("timed out after {}s", check.timeout)
        } else {
            format!("exit {last_exit}")
        };
        if in_start {
            start_probes += 1;
            if should_log(start_probes) {
                lines.push(format!(
                    "health {}: start period check failed after {elapsed}s ({exit})",
                    service.service
                ));
            }
        } else {
            failures += 1;
            if should_log(failures) {
                lines.push(format!(
                    "health {}: attempt {}/{} failed after {elapsed}s ({exit})",
                    service.service, failures, check.retries
                ));
            }
            if failures >= check.retries {
                current.containers[index].health = Some(state::Health {
                    status: "unhealthy".to_owned(),
                    attempts: failures,
                    last_exit,
                    checked_at: now_unix(),
                });
                state::save(home, current)?;
                lines.push(format!(
                    "health {}: unhealthy after {elapsed}s (attempt {}/{})",
                    service.service, failures, check.retries
                ));
                let last = if timed_out {
                    format!("(last attempt timed out after {}s)", check.timeout)
                } else {
                    format!("(last exit {last_exit})")
                };
                let output = snippet(&captured.stdout, &captured.stderr);
                let detail = if output.is_empty() {
                    String::new()
                } else {
                    format!("\nLast output: {output}")
                };
                bail!(
                    "Service {} ({container}) did not become healthy after {elapsed}s and {failures} attempts {last}.{detail}\n{} Run down to clean up the project.",
                    service.service,
                    blocked_sentence(&dependents)
                );
            }
        }

        let next = probe_start + interval;
        let now = Instant::now();
        if next > now {
            let wake = next.min(service_deadline).min(project_deadline);
            std::thread::sleep(wake.saturating_duration_since(now));
        }
    }
}
