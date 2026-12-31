use super::*;
use super::cluster::*;
use super::forward::*;
use super::resources::*;

    use super::*;

    #[test]
    fn pins_are_well_formed() {
        assert_eq!(K3S_SHA256_ARM64.len(), 64);
        assert!(K3S_SHA256_ARM64.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(K3S_VERSION.starts_with('v'));
        assert!(K3S_VERSION.contains("+k3s"));
    }

    #[test]
    fn dns_labels_are_strict() {
        for ok in ["default", "kube-system", "nginx-1", "a", "0abc"] {
            assert!(dns_label(ok, "namespace").is_ok(), "{ok}");
        }
        let long = "a".repeat(64);
        for bad in [
            "",
            "-web",
            "web-",
            "Web",
            "web_1",
            "a.b",
            long.as_str(),
            "web;rm",
        ] {
            assert!(dns_label(bad, "namespace").is_err(), "{bad}");
        }
    }

    #[test]
    fn ports_are_validated() {
        assert_eq!(local_port("18080").unwrap(), 18080);
        assert_eq!(remote_port("80").unwrap(), 80);
        for bad in ["80", "0", "70000", "abc", "6445", "55229"] {
            assert!(local_port(bad).is_err(), "{bad}");
        }
        for bad in ["0", "70000", "abc"] {
            assert!(remote_port(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn namespace_arguments_are_validated() {
        assert_eq!(
            namespace_args(&[]).unwrap(),
            ["--namespace".to_owned(), "default".to_owned()]
        );
        assert_eq!(
            namespace_args(&["--namespace".to_owned(), "kube-system".to_owned()]).unwrap(),
            ["--namespace".to_owned(), "kube-system".to_owned()]
        );
        assert_eq!(
            namespace_args(&["--all-namespaces".to_owned()]).unwrap(),
            ["--all-namespaces".to_owned()]
        );
        for bad in [
            vec!["--namespace".to_owned(), "Bad".to_owned()],
            vec!["--namespace".to_owned(), "web;rm".to_owned()],
            vec!["--namespace".to_owned()],
            vec!["other".to_owned()],
        ] {
            assert!(namespace_args(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn disable_arguments_match_the_ui_contract() {
        let no_args: Vec<String> = Vec::new();
        assert!(!disable_arguments(&no_args).unwrap());
        assert!(disable_arguments(&["--delete-data".to_owned()]).unwrap());
        for bad in [
            vec!["--yes".to_owned()],
            vec!["--delete-data".to_owned(), "--yes".to_owned()],
        ] {
            assert!(disable_arguments(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn guest_commands_quote_every_value() {
        assert_eq!(
            remote_script("install", &[K3S_VERSION, "abc"]),
            "sudo -n bash -s -- 'install' 'v1.37.4+k3s1' 'abc'"
        );
        assert_eq!(
            remote_script("uninstall", &["--delete-data"]),
            "sudo -n bash -s -- 'uninstall' '--delete-data'"
        );
        assert_eq!(
            remote_kubectl(&["logs", "-n", "default", "web", "--tail", "5"]),
            "sudo -n k3s kubectl 'logs' '-n' 'default' 'web' '--tail' '5'"
        );
        // A quote in a value is spliced, never left to terminate the word.
        assert_eq!(remote_kubectl(&["a'b"]), "sudo -n k3s kubectl 'a'\"'\"'b'");
    }

    #[test]
    fn kubeconfig_is_extracted_and_rewritten() {
        let yaml = "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: Y2E=\n    server: https://127.0.0.1:6443\n  name: default\nusers:\n- name: default\n  user:\n    client-certificate-data: Y2VydA==\n    client-key-data: a2V5\n";
        let fields = kubeconfig_fields(yaml).unwrap();
        let out = render_kubeconfig(&fields);
        assert!(out.contains("server: https://127.0.0.1:6445"));
        assert!(out.contains("certificate-authority-data: Y2E="));
        assert!(out.contains("client-certificate-data: Y2VydA=="));
        assert!(out.contains("client-key-data: a2V5"));
        assert!(!out.contains("6443"));
        for bad in [
            yaml.replace("    server: https://127.0.0.1:6443\n", ""),
            format!("{yaml}    server: https://127.0.0.1:6443\n"),
            yaml.replace("https://127.0.0.1:6443", "https://10.0.0.1:6443"),
            yaml.replace("Y2E=", "not base64!"),
            yaml.replace("a2V5", ""),
        ] {
            assert!(kubeconfig_fields(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pods_are_normalized() {
        let now = 1_800_000_000;
        let pod = json!({
            "metadata": {"name": "web-1", "namespace": "default", "creationTimestamp": "2026-12-20T00:00:00Z"},
            "spec": {
                "nodeName": "kiln-docker",
                "containers": [{
                    "name": "web",
                    "image": "nginx:1.27",
                    "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}},
                    "ports": [{"containerPort": 80, "protocol": "TCP"}]
                }]
            },
            "status": {
                "phase": "Running",
                "containerStatuses": [{"ready": true, "restartCount": 2, "state": {}}]
            }
        });
        let row = pod_row(&pod, now);
        assert_eq!(row["name"], "web-1");
        assert_eq!(row["state"], "Running");
        assert_eq!(row["source"], "nginx:1.27");
        assert_eq!(row["k8s"]["namespace"], "default");
        assert_eq!(row["k8s"]["restarts"], 2);
        assert_eq!(row["k8s"]["ready"], "1/1");
        assert_eq!(row["k8s"]["ports"], json!(["80/TCP"]));
        assert_eq!(row["limits"], "cpu=100m memory=64Mi");
        assert_eq!(row["k8s"]["ageSeconds"], now - 1_797_724_800);
        assert!(row["detail"].as_str().unwrap().contains("2 restarts"));

        // A waiting reason wins over the phase for the display state.
        let crashing = json!({
            "metadata": {"name": "x", "namespace": "default"},
            "spec": {"containers": []},
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "ready": false,
                    "restartCount": 5,
                    "state": {"waiting": {"reason": "CrashLoopBackOff"}}
                }]
            }
        });
        assert_eq!(pod_row(&crashing, now)["state"], "CrashLoopBackOff");
    }

    #[test]
    fn services_are_normalized() {
        let now = 1_800_000_000;
        let service = json!({
            "metadata": {"name": "web", "namespace": "default", "creationTimestamp": "2026-12-23T00:00:00Z"},
            "spec": {
                "type": "ClusterIP",
                "clusterIP": "10.43.0.10",
                "selector": {"app": "web"},
                "ports": [{"port": 80, "protocol": "TCP", "targetPort": 8080}]
            }
        });
        let row = service_row(&service, now);
        assert_eq!(row["name"], "web");
        assert_eq!(row["state"], "Active");
        assert_eq!(row["k8s"]["clusterIP"], "10.43.0.10");
        assert_eq!(row["k8s"]["ports"], json!(["80/TCP → 8080"]));
        assert_eq!(row["k8s"]["selector"], "app=web");
        assert_eq!(row["k8s"]["phase"], "active");
        let headless = json!({
            "metadata": {"name": "h", "namespace": "default"},
            "spec": {"clusterIP": "None", "ports": []}
        });
        assert_eq!(service_row(&headless, now)["k8s"]["phase"], "headless");
    }

    #[test]
    fn ages_are_compact() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(59), "59s");
        assert_eq!(format_age(60), "1m");
        assert_eq!(format_age(3600), "1h");
        assert_eq!(format_age(86_400 * 3 + 5), "3d");
        assert_eq!(timestamp_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(timestamp_secs("2026-12-23T00:00:00Z"), Some(1_797_984_000));
        for bad in ["", "not a time", "2026-13-01T00:00:00Z", "2026-12-23"] {
            assert_eq!(timestamp_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn status_lines_are_parsed() {
        let status = parse_status(
            "installed=yes\nactive=yes\nboot=no\nnode=Ready\nversion=v1.37.4+k3s1\n\
             mem_total_mib=3900\nmem_available_mib=3000\nk3s_rss_mib=700\n",
        );
        assert!(status.installed);
        assert!(status.active);
        assert!(!status.boot);
        assert_eq!(status.node, "Ready");
        assert_eq!(status.version, "v1.37.4+k3s1");
        assert_eq!(status.mem_total_mib, 3900);
        assert_eq!(status.mem_available_mib, 3000);
        assert_eq!(status.k3s_rss_mib, 700);
        let empty = parse_status("garbage\n");
        assert!(!empty.installed);
        assert_eq!(empty.node, "Absent");
        assert_eq!(empty.version, "-");
    }

    #[test]
    fn forward_metadata_round_trips() {
        let meta = ForwardMeta {
            pid: 4242,
            local: 18080,
            remote: 8080,
            host: "10.43.0.10".to_owned(),
        };
        assert_eq!(parse_forward(&render_forward(&meta)), Some(meta));
        for bad in [
            "",
            "{}",
            r#"{"pid":0,"localPort":18080,"remotePort":80,"host":"10.43.0.10"}"#,
            r#"{"pid":1,"localPort":80,"remotePort":80,"host":"10.43.0.10"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":0,"host":"10.43.0.10"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":"not an ip"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80}"#,
        ] {
            assert_eq!(parse_forward(bad), None, "{bad}");
        }
        assert!(forward_command(
            "/usr/bin/ssh -N -L 127.0.0.1:18080:10.43.0.10:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
        assert!(!forward_command(
            "/usr/bin/ssh -N -L 127.0.0.1:18081:10.43.0.10:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
        assert!(!forward_command(
            "/usr/bin/ssh -N -L 127.0.0.1:18080:10.0.0.1:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
        assert!(!forward_command(
            "/bin/ssh -N -L 127.0.0.1:18080:10.43.0.10:8080 ubuntu@127.0.0.1",
            18080,
            "10.43.0.10",
            8080
        ));
    }

    #[test]
    fn tunnel_arguments_are_loopback_only() {
        let args = api_tunnel_args();
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-L", "127.0.0.1:6445:127.0.0.1:6443"]));
        assert!(args.iter().any(|arg| arg == "ExitOnForwardFailure=yes"));
        assert!(args.iter().any(|arg| arg == "ControlMaster=no"));
        assert!(args.iter().any(|arg| arg == "ControlPath=none"));
        assert!(!args.iter().any(|arg| arg.contains("0.0.0.0")));
    }

    fn sample_kubeconfig() -> String {
        [
            "apiVersion: v1",
            "clusters:",
            "- cluster:",
            "    certificate-authority-data: Y2E=",
            "    server: https://127.0.0.1:6443",
            "  name: default",
            "users:",
            "- name: default",
            "  user:",
            "    client-certificate-data: Y2VydA==",
            "    client-key-data: a2V5",
            "",
        ]
        .join("\n")
    }

    #[test]
    fn kubeconfig_accepts_quoted_fields_and_rejects_bad_base64() {
        let quoted = sample_kubeconfig()
            .replace(
                "server: https://127.0.0.1:6443",
                "server: \"https://127.0.0.1:6443\"",
            )
            .replace("Y2E=", "'Y2E='");
        let fields = kubeconfig_fields(&quoted).unwrap();
        assert_eq!(fields.certificate_authority, "Y2E=");
        assert_eq!(fields.client_certificate, "Y2VydA==");
        assert_eq!(fields.client_key, "a2V5");

        let base = sample_kubeconfig();
        for bad in [
            "Y2E",   // length is not a multiple of four
            "Y2E==", // still not a multiple of four
            "Y=E=",  // padding in the middle
            "Y2E!",  // outside the base64 alphabet
            "Y2 E",  // whitespace
            "",      // empty value
        ] {
            let yaml = base.replace("Y2E=", bad);
            assert!(kubeconfig_fields(&yaml).is_err(), "{bad:?}");
        }
        // A duplicate field is rejected even if both values are valid.
        let duplicate = base.replace("Y2E=", "Y2E=\n    certificate-authority-data: Y2E=");
        assert!(kubeconfig_fields(&duplicate).is_err());
        for key in [
            "certificate-authority-data",
            "client-certificate-data",
            "client-key-data",
        ] {
            let missing = base
                .lines()
                .filter(|line| !line.trim_start().starts_with(key))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(kubeconfig_fields(&missing).is_err(), "{key}");
        }
        assert!(kubeconfig_fields(&base.replace("6443", "6444")).is_err());
        assert!(kubeconfig_fields(&base.replace("https://", "http://")).is_err());
    }

    #[test]
    fn timestamp_components_are_bounded() {
        assert!(timestamp_secs("2024-02-29T12:34:56Z").is_some());
        assert!(timestamp_secs("2026-12-23T23:59:59Z").is_some());
        assert!(timestamp_secs("2026-01-01T00:00:60Z").is_some());
        for bad in [
            "",
            "2026-01-01T00:00:00",
            "2026-01-01 00:00:00Z",
            "2026/01/01T00:00:00Z",
            "abcd-01-01T00:00:00Z",
            "2026-00-01T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-01-00T00:00:00Z",
            "2026-01-32T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:60:00Z",
            "2026-01-01T00:00:61Z",
            "1969-12-31T23:59:59Z",
            "9999-99-99T99:99:99Z",
        ] {
            assert_eq!(timestamp_secs(bad), None, "{bad}");
        }
        // A future creation timestamp saturates instead of underflowing.
        assert_eq!(
            age_of(Some("2030-01-01T00:00:00Z"), 1_000),
            ("0s".to_owned(), 0)
        );
        assert_eq!(age_of(Some("garbage"), 1_000), ("0s".to_owned(), 0));
        assert_eq!(age_of(None, 1_000), ("0s".to_owned(), 0));
        assert_eq!(format_age(3599), "59m");
        assert_eq!(format_age(86_399), "23h");
    }

    #[test]
    fn status_item_phase_matrix_and_field_gating() {
        let ready = parse_status(
            "installed=yes\nactive=yes\nboot=yes\nnode=Ready\nversion=v1.37.4+k3s1\n\
             mem_total_mib=3900\nmem_available_mib=3000\nk3s_rss_mib=700\n",
        );
        let running = status_item(true, true, &ready, true, true);
        assert_eq!(running["name"], "Kiln Docker VM");
        assert_eq!(running["key"], "kiln-docker/cluster");
        assert_eq!(running["source"], "k3s v1.37.4+k3s1");
        assert_eq!(running["state"], "Running");
        let detail = running["detail"].as_str().unwrap();
        assert!(detail.contains("Node Ready"), "{detail}");
        assert!(detail.contains("k3s 700 MiB RSS"), "{detail}");
        assert!(detail.contains("Memory 900/3900 MiB"), "{detail}");
        assert!(detail.contains("API 127.0.0.1:6445"), "{detail}");
        assert_eq!(running["k8s"]["phase"], "running");
        assert_eq!(running["k8s"]["healthy"], true);
        assert_eq!(running["k8s"]["tunnel"], true);
        assert_eq!(running["k8s"]["kubeconfig"], true);
        assert_eq!(running["k8s"]["version"], "v1.37.4+k3s1");
        assert_eq!(running["k8s"]["boot"], true);

        let no_tunnel = status_item(true, true, &ready, false, false);
        assert!(no_tunnel["detail"]
            .as_str()
            .unwrap()
            .contains("API tunnel stopped"));
        assert_eq!(no_tunnel["k8s"]["tunnel"], false);
        assert_eq!(no_tunnel["k8s"]["kubeconfig"], false);

        let starting = parse_status(
            "installed=yes\nactive=yes\nboot=no\nnode=NotReady\nversion=v1.37.4+k3s1\n",
        );
        let starting_item = status_item(true, true, &starting, true, false);
        assert_eq!(starting_item["state"], "Starting");
        assert_eq!(starting_item["k8s"]["phase"], "starting");
        assert_eq!(starting_item["k8s"]["healthy"], false);
        assert!(starting_item["detail"]
            .as_str()
            .unwrap()
            .contains("Node NotReady"));
        assert!(starting_item["detail"]
            .as_str()
            .unwrap()
            .contains("k3s 0 MiB RSS"));

        let stopped = parse_status("installed=yes\nactive=no\nnode=Ready\nversion=v1.37.4+k3s1\n");
        let stopped_item = status_item(true, true, &stopped, true, false);
        assert_eq!(stopped_item["state"], "Stopped");
        assert_eq!(stopped_item["k8s"]["phase"], "stopped");
        assert_eq!(stopped_item["k8s"]["boot"], false);

        let disabled = parse_status("node=Absent\nversion=-\n");
        let disabled_item = status_item(true, false, &disabled, false, false);
        assert_eq!(disabled_item["state"], "Not Set Up");
        assert_eq!(disabled_item["source"], "-");
        assert_eq!(disabled_item["k8s"]["phase"], "disabled");
        assert!(disabled_item["detail"]
            .as_str()
            .unwrap()
            .contains("not enabled"));
        assert!(disabled_item["k8s"].get("version").is_none());
        assert!(disabled_item["k8s"].get("boot").is_none());

        // An installed cluster always reports version and boot, even when the
        // version/detail data is missing.
        let bare = parse_status("installed=yes\n");
        let bare_item = status_item(true, true, &bare, true, false);
        assert_eq!(bare_item["source"], "-");
        assert_eq!(bare_item["k8s"]["version"], "-");
        assert_eq!(bare_item["k8s"]["boot"], false);

        let vm_stopped = status_item(false, false, &disabled, false, false);
        assert_eq!(vm_stopped["state"], "Not Set Up");
        assert_eq!(vm_stopped["k8s"]["phase"], "disabled");
        assert!(vm_stopped["detail"]
            .as_str()
            .unwrap()
            .contains("Docker VM is not running"));
        let vm_stopped_enabled = status_item(false, true, &ready, false, true);
        assert_eq!(vm_stopped_enabled["state"], "Stopped");
        assert_eq!(vm_stopped_enabled["k8s"]["phase"], "stopped");
        assert!(vm_stopped_enabled["detail"]
            .as_str()
            .unwrap()
            .contains("Docker VM is not running"));
    }

    #[test]
    fn parse_status_ignores_invalid_values_and_last_line_wins() {
        let status = parse_status(
            "installed=Yes\nactive=true\nboot=no\n\
             mem_total_mib=abc\nmem_available_mib=-1\nk3s_rss_mib=12\nk3s_rss_mib=34\n\
             garbage line\nunknown=value\n",
        );
        assert!(!status.installed);
        assert!(!status.active);
        assert!(!status.boot);
        assert_eq!(status.mem_total_mib, 0);
        assert_eq!(status.mem_available_mib, 0);
        assert_eq!(status.k3s_rss_mib, 34);
        assert_eq!(status.node, "Absent");
        assert_eq!(status.version, "-");
    }

    #[test]
    fn service_rows_cover_pending_headless_and_port_shapes() {
        let now = 1_800_000_000;
        let pending = json!({
            "metadata": {"name": "api", "namespace": "default"},
            "spec": {"type": "NodePort"}
        });
        let row = service_row(&pending, now);
        assert_eq!(row["key"], "kiln-docker/default/service/api");
        assert_eq!(row["source"], "NodePort");
        assert_eq!(row["state"], "Pending");
        assert_eq!(row["detail"], "NodePort");
        assert_eq!(row["k8s"]["phase"], "pending");
        assert_eq!(row["k8s"]["clusterIP"], "");
        assert_eq!(row["k8s"]["selector"], "");
        assert_eq!(row["k8s"]["ports"], json!([]));
        assert_eq!(row["k8s"]["age"], "0s");
        assert_eq!(row["k8s"]["ageSeconds"], 0);

        let headless = json!({
            "metadata": {"name": "db", "namespace": "data", "creationTimestamp": "2026-12-23T00:00:00Z"},
            "spec": {
                "type": "ClusterIP",
                "clusterIP": "None",
                "selector": {"app": "web", "tier": "db"},
                "ports": [
                    {"port": 5432, "protocol": "TCP", "targetPort": "postgres"},
                    {"port": 53, "protocol": "UDP", "targetPort": 5353},
                    {"port": 0}
                ]
            }
        });
        let row = service_row(&headless, now);
        assert_eq!(row["state"], "Headless");
        assert_eq!(row["k8s"]["phase"], "headless");
        assert_eq!(
            row["k8s"]["ports"],
            json!(["5432/TCP → postgres", "53/UDP → 5353", "0/TCP"])
        );
        assert_eq!(row["k8s"]["selector"], "app=web,tier=db");
        assert_eq!(
            row["detail"],
            "ClusterIP None · 5432/TCP → postgres, 53/UDP → 5353, 0/TCP"
        );
        assert!(row["k8s"]["ageSeconds"].as_u64().unwrap() > 0);

        let active = json!({
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"clusterIP": "10.43.0.10", "selector": {"app": 1}}
        });
        let row = service_row(&active, now);
        assert_eq!(row["state"], "Active");
        assert_eq!(row["detail"], "ClusterIP 10.43.0.10");
        assert_eq!(row["k8s"]["selector"], "app=");
    }

    #[test]
    fn pod_rows_cover_readiness_phases_and_fallbacks() {
        let now = 1_800_000_000;
        let not_ready = json!({
            "metadata": {"name": "web", "namespace": "default", "creationTimestamp": "2030-01-01T00:00:00Z"},
            "spec": {
                "nodeName": "kiln-docker",
                "containers": [
                    {"name": "a", "image": "nginx:1", "resources": {"requests": {"memory": "64Mi", "cpu": 1}}},
                    {"name": "b", "image": "nginx:2", "ports": [{"containerPort": 80}, {"containerPort": 0, "protocol": "UDP"}, {}]}
                ]
            },
            "status": {
                "phase": "Running",
                "containerStatuses": [
                    {"ready": true, "restartCount": 2, "state": {"waiting": {"reason": ""}}},
                    {"ready": false, "restartCount": 1, "state": {"waiting": {"reason": "ImagePullBackOff"}}}
                ]
            }
        });
        let row = pod_row(&not_ready, now);
        assert_eq!(row["state"], "ImagePullBackOff");
        assert_eq!(row["k8s"]["ready"], "1/2");
        assert_eq!(row["k8s"]["restarts"], 3);
        assert_eq!(row["k8s"]["phase"], "running");
        assert_eq!(row["k8s"]["ports"], json!(["80/TCP", "0/UDP"]));
        assert_eq!(row["limits"], "memory=64Mi");
        assert_eq!(row["k8s"]["age"], "0s");
        assert_eq!(row["detail"], "Ready 1/2 · 3 restarts · kiln-docker · 0s");

        let not_ready_running = json!({
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"containers": [{"name": "a"}, {"name": "b"}]},
            "status": {
                "phase": "Running",
                "containerStatuses": [{"ready": true, "state": {}}]
            }
        });
        let row = pod_row(&not_ready_running, now);
        assert_eq!(row["state"], "Not Ready");
        assert_eq!(row["k8s"]["ready"], "1/2");
        assert_eq!(row["limits"], "");

        for (phase, token) in [
            ("Succeeded", "stopped"),
            ("Failed", "failed"),
            ("Pending", "pending"),
            ("SomethingElse", "pending"),
        ] {
            let pod = json!({
                "metadata": {"name": "p", "namespace": "default"},
                "status": {"phase": phase, "containerStatuses": []}
            });
            let row = pod_row(&pod, now);
            assert_eq!(row["state"], phase);
            assert_eq!(row["k8s"]["phase"], token);
        }

        let empty = pod_row(&json!({}), now);
        assert_eq!(empty["name"], "");
        assert_eq!(empty["source"], "");
        assert_eq!(empty["state"], "Unknown");
        assert_eq!(empty["limits"], "");
        assert_eq!(empty["k8s"]["ready"], "0/0");
        assert_eq!(empty["k8s"]["ports"], json!([]));
        assert_eq!(empty["k8s"]["ageSeconds"], 0);
        assert_eq!(empty["key"], "kiln-docker//pod/");
    }

    #[test]
    fn capped_keeps_exactly_the_limit_and_appends_a_notice() {
        let items = |count: usize| {
            (0..count)
                .map(|index| json!({"key": format!("item-{index}")}))
                .collect::<Vec<_>>()
        };
        let exact = capped(items(MAX_ITEMS));
        let exact_items = exact["items"].as_array().unwrap();
        assert_eq!(exact_items.len(), MAX_ITEMS);
        assert_eq!(exact_items[0]["key"], "item-0");
        assert!(exact_items.iter().all(|item| item["key"] != "notice"));

        let over = capped(items(MAX_ITEMS + 1));
        let over_items = over["items"].as_array().unwrap();
        assert_eq!(over_items.len(), MAX_ITEMS + 1);
        let last = format!("item-{}", MAX_ITEMS - 1);
        assert_eq!(over_items[MAX_ITEMS - 1]["key"], last.as_str());
        let notice = &over_items[MAX_ITEMS];
        assert_eq!(notice["key"], "notice");
        assert_eq!(notice["name"], "Truncated");
        assert_eq!(notice["state"], "Truncated");
        assert_eq!(notice["detail"], "Showing the first 500 items");
        assert_eq!(notice["k8s"]["kind"], "notice");
        assert_eq!(notice["k8s"]["phase"], "error");
    }

    #[test]
    fn forward_metadata_rejects_out_of_range_and_mistyped_fields() {
        let good =
            r#"{"pid":1,"localPort":1024,"remotePort":65535,"host":"10.43.0.10","extra":true}"#;
        assert_eq!(
            parse_forward(good),
            Some(ForwardMeta {
                pid: 1,
                local: 1024,
                remote: 65535,
                host: "10.43.0.10".to_owned(),
            })
        );
        let max_pid = format!(
            r#"{{"pid":{},"localPort":65535,"remotePort":1,"host":"127.0.0.1"}}"#,
            u32::MAX
        );
        assert!(parse_forward(&max_pid).is_some());
        for bad in [
            r#"{"pid":4294967296,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":-1,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1.5,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":"1","localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":true,"localPort":18080,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":1023,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":65536,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":-1,"remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":"18080","remotePort":80,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":65536,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":-1,"host":"10.0.0.1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":"::1"}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":"10.0.0.1 "}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":""}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":123}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80,"host":null}"#,
            r#"{"pid":1,"localPort":18080,"remotePort":80}"#,
            "[]",
            "null",
            "",
        ] {
            assert_eq!(parse_forward(bad), None, "{bad}");
        }

        let meta = ForwardMeta {
            pid: 4242,
            local: 18080,
            remote: 8080,
            host: "10.43.0.10".to_owned(),
        };
        let rendered = render_forward(&meta);
        assert!(rendered.contains(r#""provider":"docker""#));
        assert_eq!(parse_forward(&rendered), Some(meta.clone()));

        let active = forward_item(&meta, true);
        assert_eq!(active["key"], "forward/127.0.0.1:18080");
        assert_eq!(active["name"], "18080");
        assert_eq!(active["source"], "10.43.0.10:8080");
        assert_eq!(active["state"], "Active");
        assert_eq!(
            active["detail"],
            "127.0.0.1:18080 → 10.43.0.10:8080 · pid 4242"
        );
        assert_eq!(active["localPorts"], json!([18080]));
        assert_eq!(active["k8s"]["kind"], "forward");
        assert_eq!(active["k8s"]["phase"], "active");
        assert_eq!(active["k8s"]["localPort"], 18080);
        assert_eq!(active["k8s"]["remotePort"], 8080);
        assert_eq!(active["k8s"]["target"], "10.43.0.10");
        assert_eq!(active["k8s"]["healthy"], true);
        assert_eq!(forward_item(&meta, false)["state"], "Started");
    }

    #[test]
    fn resolve_target_rejects_bad_shapes_before_calling_kubectl() {
        for bad in [
            "web",
            "svc/",
            "svc/Bad_Name",
            "deploy/web",
            "/web",
            "svc/web/extra",
        ] {
            assert!(resolve_target("default", bad).is_err(), "{bad}");
        }
    }
