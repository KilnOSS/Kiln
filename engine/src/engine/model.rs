use anyhow::{bail, ensure, Context, Result};
use serde::de::{DeserializeSeed, SeqAccess, Visitor};
use serde_json::{json, Value};
use std::{fmt, fmt::Write as _};

/// A pathological runtime can return thousands of rows inside the 512 KiB
/// output cap, and every parsed row costs far more than its raw bytes. Bound
/// inventories by rows as well as bytes so the engine stays under ~10 MiB.
pub(crate) const MAX_ITEMS: usize = 5_000;

/// Keep at most `cap` items. Returns false when `item` was dropped, so the
/// caller can stop mapping and report truncation instead of growing unbounded.
pub(crate) fn push_capped<T>(items: &mut Vec<T>, item: T, cap: usize) -> bool {
    if items.len() >= cap {
        return false;
    }
    items.push(item);
    true
}

/// Project a runtime's JSON array one element at a time.
///
/// Parsing the whole array into a `Vec<Value>` first costs roughly ten times
/// the raw text in peak memory, and the raw text is already capped at 512 KiB.
/// A seed walks the sequence instead, so only the current element and the
/// projected rows are alive. Returns the rows and whether the row cap was hit.
pub(crate) fn project_rows(raw: &str, action: &str, docker: bool) -> Result<(Vec<Value>, bool)> {
    struct Sink<'a> {
        action: &'a str,
        docker: bool,
        items: Vec<Value>,
        truncated: bool,
    }

    impl<'de> DeserializeSeed<'de> for &mut Sink<'_> {
        type Value = ();

        fn deserialize<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_seq(self)
        }
    }

    impl<'de> Visitor<'de> for &mut Sink<'_> {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an array of runtime rows")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
            while let Some(value) = seq.next_element::<Value>()? {
                // Keep draining after the cap: serde_json requires the
                // sequence to be consumed to its closing bracket, and only
                // the mapping (not the parse) is what we can skip.
                if self.truncated {
                    continue;
                }
                let row =
                    row(&value, self.action, self.docker).map_err(serde::de::Error::custom)?;
                if !push_capped(&mut self.items, row, MAX_ITEMS) {
                    self.truncated = true;
                }
            }
            Ok(())
        }
    }

    let mut sink = Sink {
        action,
        docker,
        items: Vec::new(),
        truncated: false,
    };
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    (&mut sink).deserialize(&mut deserializer)?;
    if !sink.truncated {
        // Reject trailing garbage exactly like `from_str` did.
        deserializer.end()?;
    }
    Ok((sink.items, sink.truncated))
}

/// The one-line note shown when a listing was shortened. `None` keeps the
/// reply's normal shape when nothing was dropped.
pub(crate) fn truncation_note(shown: usize, truncated: bool) -> Option<String> {
    truncated.then(|| format!("Showing the first {shown} items; output truncated by Kiln"))
}

fn field<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn row(v: &Value, k: &str, d: bool) -> Result<Value> {
    let f = |p| field(v, p);
    let (id, name, source, status, detail) = match (d, k) {
        (false, "containers") => (
            f("/id"),
            f("/id"),
            f("/configuration/image/reference"),
            f("/status/state"),
            f("/status/networks/0/ipv4Address"),
        ),
        (false, "images") => (
            f("/id"),
            f("/configuration/name"),
            f("/variants/0/config/architecture"),
            "",
            f("/configuration/creationDate"),
        ),
        (false, "networks") => (
            f("/id"),
            f("/id"),
            f("/configuration/mode"),
            "",
            f("/status/ipv4Subnet"),
        ),
        (false, "volumes") => (
            f("/id"),
            f("/configuration/name"),
            f("/configuration/format"),
            "",
            f("/configuration/creationDate"),
        ),
        (true, "containers") => (f("/ID"), f("/Names"), f("/Image"), f("/State"), f("/Ports")),
        (true, "images") => (f("/ID"), f("/Repository"), f("/Tag"), "", f("/Size")),
        (true, "networks") => (f("/ID"), f("/Name"), f("/Driver"), "", f("/Scope")),
        (true, "volumes") => (f("/Name"), f("/Name"), f("/Driver"), "", f("/Scope")),
        _ => bail!("Unsupported resource"),
    };
    ensure!(!id.is_empty(), "Unexpected runtime format");
    let mut local_ports = Vec::new();
    // Keep `detail` borrowed: the published-ports string replaces it for Apple
    // containers, so owning it first would only throw that copy away.
    let mut published = None;
    if !d && k == "containers" {
        if let Some(ports) = v
            .pointer("/configuration/publishedPorts")
            .and_then(Value::as_array)
        {
            let mut rendered = String::new();
            for p in ports {
                if p["hostAddress"] == "127.0.0.1" && p["proto"] == "tcp" {
                    if let Some(port) = p["hostPort"].as_u64().and_then(|p| u16::try_from(p).ok()) {
                        if port > 0 {
                            local_ports.push(port);
                        }
                    }
                }
                if let (Some(host), Some(host_port), Some(port)) = (
                    p["hostAddress"].as_str(),
                    p["hostPort"].as_u64(),
                    p["containerPort"].as_u64(),
                ) {
                    if !rendered.is_empty() {
                        rendered.push_str(", ");
                    }
                    let _ = write!(rendered, "{host}:{host_port} → {port}");
                }
            }
            if !rendered.is_empty() {
                published = Some(rendered);
            }
        }
    } else if d && k == "containers" {
        local_ports = docker_local_ports(detail);
    }
    let detail = published.unwrap_or_else(|| detail.to_owned());
    Ok(
        json!({"key":id,"name":name,"source":source,"state":status,"detail":detail,"limits":limits(v),"localPorts":local_ports}),
    )
}

/// Host ports Docker published, parsed from entries like
/// `127.0.0.1:8080->80/tcp`. Entries without a host port (`80/tcp`) are skipped.
fn docker_local_ports(ports: &str) -> Vec<u16> {
    let mut out = Vec::new();
    for entry in ports.split(',') {
        let Some((host, _)) = entry.trim().split_once("->") else {
            continue;
        };
        let Some((_, port)) = host.rsplit_once(':') else {
            continue;
        };
        if let Ok(port) = port.parse::<u16>() {
            if port > 0 && !out.contains(&port) {
                out.push(port);
            }
        }
    }
    out
}

pub(crate) fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

pub(crate) fn limits(v: &Value) -> String {
    let Some(r) = v.pointer("/configuration/resources") else {
        return String::new();
    };
    let cpus = r["cpus"].as_u64().unwrap_or(0);
    let memory = r["memoryInBytes"].as_u64().unwrap_or(0);
    match (cpus, memory) {
        (0, 0) => String::new(),
        (c, 0) => format!("{c} CPU"),
        (0, m) => human_bytes(m),
        (c, m) => format!("{c} CPU · {}", human_bytes(m)),
    }
}

pub(crate) fn target(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty() && !s.starts_with('-') && !s.contains(char::is_whitespace),
        "Expected an image or resource name"
    );
    Ok(s)
}

/// Parse `host:guest` into two nonzero ports. Shared by every provider so the
/// accepted syntax never drifts between the Apple and Docker paths.
pub(crate) fn ports(spec: &str) -> Result<(u16, u16)> {
    let (host, guest) = spec.split_once(':').context("Enter host:container ports")?;
    let (host, guest) = (host.parse::<u16>()?, guest.parse::<u16>()?);
    ensure!(host > 0 && guest > 0, "Ports must be between 1 and 65535");
    Ok((host, guest))
}

pub(crate) fn publish(spec: &str) -> Result<String> {
    let (host, guest) = ports(spec)?;
    Ok(format!("127.0.0.1:{host}:{guest}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::push_quoted;

    fn quote(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        push_quoted(&mut out, s);
        out
    }

    #[test]
    fn apple() {
        let r=row(&json!({"id":"api","configuration":{"image":{"reference":"redis"}},"status":{"state":"running"}}),"containers",false).unwrap();
        assert_eq!(r["source"], "redis");
        assert_eq!(r["state"], "running");
    }

    #[test]
    fn docker() {
        let r = row(
            &json!({"ID":"abc","Names":"db","State":"exited"}),
            "containers",
            true,
        )
        .unwrap();
        assert_eq!(r["name"], "db");
    }

    #[test]
    fn docker_published_ports() {
        assert_eq!(
            docker_local_ports("127.0.0.1:8080->80/tcp, 0.0.0.0:8443->443/tcp"),
            [8080, 8443]
        );
        assert_eq!(docker_local_ports("80/tcp"), Vec::<u16>::new());
        assert_eq!(docker_local_ports(":::9090->90/tcp"), [9090]);
        assert_eq!(
            docker_local_ports("127.0.0.1:8080->80/tcp, 127.0.0.1:8080->81/tcp"),
            [8080]
        );
        let r = row(
            &json!({"ID":"abc","Names":"web","State":"running","Ports":"127.0.0.1:8080->80/tcp"}),
            "containers",
            true,
        )
        .unwrap();
        assert_eq!(r["localPorts"], json!([8080]));
    }

    #[test]
    fn port_details() {
        let data = json!({"id":"web","configuration":{"publishedPorts":[{"hostAddress":"127.0.0.1","hostPort":8080,"containerPort":80}]}});
        assert_eq!(
            row(&data, "containers", false).unwrap()["detail"],
            "127.0.0.1:8080 → 80"
        );
    }

    #[test]
    fn port_pairs() {
        assert_eq!(ports("8080:80").unwrap(), (8080, 80));
        assert_eq!(publish("8080:80").unwrap(), "127.0.0.1:8080:80");
        for bad in ["80", "0:80", "0.0.0.0:80:80", "65536:80"] {
            assert!(publish(bad).is_err());
        }
    }

    #[test]
    fn rows_for_each_resource() {
        let image = row(
            &json!({"id":"sha256:1","configuration":{"name":"alpine:3.22","creationDate":"2026-01-01"}}),
            "images",
            false,
        )
        .unwrap();
        assert_eq!(image["name"], "alpine:3.22");
        let network = row(
            &json!({"id":"dev","configuration":{"mode":"nat"},"status":{"ipv4Subnet":"192.168.64.0/24"}}),
            "networks",
            false,
        )
        .unwrap();
        assert_eq!(network["detail"], "192.168.64.0/24");
        let volume = row(
            &json!({"id":"data","configuration":{"name":"data","format":"ext4"}}),
            "volumes",
            false,
        )
        .unwrap();
        assert_eq!(volume["source"], "ext4");
        let docker_volume = row(
            &json!({"Name":"cache","Driver":"local","Scope":"local"}),
            "volumes",
            true,
        )
        .unwrap();
        assert_eq!(docker_volume["name"], "cache");
    }

    #[test]
    fn multiple_ports() {
        let data = json!({"id":"web","configuration":{"publishedPorts":[
            {"hostAddress":"127.0.0.1","hostPort":8080,"containerPort":80,"proto":"tcp"},
            {"hostAddress":"127.0.0.1","hostPort":8443,"containerPort":443,"proto":"tcp"},
            {"hostAddress":"0.0.0.0","hostPort":9000,"containerPort":9000,"proto":"tcp"}
        ]}});
        let r = row(&data, "containers", false).unwrap();
        assert_eq!(
            r["detail"],
            "127.0.0.1:8080 → 80, 127.0.0.1:8443 → 443, 0.0.0.0:9000 → 9000"
        );
        assert_eq!(r["localPorts"], json!([8080, 8443]));
    }

    #[test]
    fn resource_limits() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512 * 1024 * 1024), "512 MiB");
        assert_eq!(human_bytes(1_073_741_824), "1 GiB");
        assert_eq!(
            limits(&json!({"configuration":{"resources":{"cpus":2,"memoryInBytes":536870912}}})),
            "2 CPU · 512 MiB"
        );
        assert_eq!(
            limits(&json!({"configuration":{"resources":{"cpus":1}}})),
            "1 CPU"
        );
        assert_eq!(limits(&json!({"configuration":{}})), "");
        let r = row(&json!({"id":"web","configuration":{"resources":{"cpus":4,"memoryInBytes":1073741824},"publishedPorts":[{"hostAddress":"127.0.0.1","hostPort":8080,"containerPort":80}]}}),"containers",false).unwrap();
        assert_eq!(r["detail"], "127.0.0.1:8080 → 80");
        assert_eq!(r["limits"], "4 CPU · 1 GiB");
    }

    #[test]
    fn rows_are_capped_and_truncation_is_reported() {
        let mut items = Vec::new();
        assert!(push_capped(&mut items, 1, 2));
        assert!(push_capped(&mut items, 2, 2));
        assert!(!push_capped(&mut items, 3, 2));
        assert_eq!(items, [1, 2]);
        assert_eq!(truncation_note(2, false), None);
        assert_eq!(
            truncation_note(2, true).unwrap(),
            "Showing the first 2 items; output truncated by Kiln"
        );
    }

    #[test]
    fn project_rows_streams_and_reports_the_cap() {
        let raw = r#"[
          {"id":"a","status":{"state":"running"}},
          {"id":"b","status":{"state":"exited"}}
        ]"#;
        let (items, truncated) = project_rows(raw, "containers", false).unwrap();
        assert_eq!(items.len(), 2);
        assert!(!truncated);
        assert_eq!(items[0]["name"], "a");

        // Trailing garbage and malformed elements still fail, as before.
        assert!(project_rows(r#"[{"id":"a"}] x"#, "containers", false).is_err());
        assert!(project_rows(r#"[{"nope":1}]"#, "containers", false).is_err());

        // The row cap stops parsing early instead of growing without bound.
        let many = format!(
            "[{}]",
            (0..MAX_ITEMS + 3)
                .map(|i| format!(r#"{{"id":"c{i}"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        let (items, truncated) = project_rows(&many, "containers", false).unwrap();
        assert_eq!(items.len(), MAX_ITEMS);
        assert!(truncated);
    }

    #[test]
    fn validation() {
        assert!(target("--privileged").is_err());
        assert!(target("").is_err());
        assert!(row(&json!({}), "containers", false).is_err());
        assert_eq!(quote("it's"), "'it'\"'\"'s'");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("'"), "''\"'\"''");
    }
}
