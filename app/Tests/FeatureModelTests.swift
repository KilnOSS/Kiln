import Foundation

/// Deterministic tests for state and configuration logic surfaced by Settings,
/// Checkpoint and Kubernetes views. No app window or runtime is required.
@main
struct FeatureModelTests {
    static func main() throws {
        try settingsDecodeAndClamp()
        try settingsSavePreservesOtherOptions()
        checkpointControlsFollowContainerState()
        try kubernetesStatusDrivesAvailableActions()
        kubernetesForwardDefaultsAndLogFiltering()
        openPortScannerParsesListeningEndpoints()
        containerDashboardParsesMetricsAndRuntimeDetails()
        containerBatchActionsValidateWholeSelection()
        containerOperationsAndPauseState()
        try runtimeCapabilitiesExplainAppleCommandGaps()
        logFrameParserMatchesDecoderSemantics()
        print("Feature model tests passed")
    }

    static func check(_ condition: Bool, _ message: String,
                      line: UInt = #line) {
        precondition(condition, "line \(line): \(message)")
    }

    static func settingsDecodeAndClamp() throws {
        let legacy = Data(#"{"vcpus":99,"memory":512,"shareRw":"/repo"}"#.utf8)
        let loaded = DockerVMSettings.decode(from: legacy)
        check(loaded == DockerVMSettings(
            cpus: 8, memoryMiB: 1024, shareRoot: "/repo"
        ), "legacy aliases clamp to the UI-supported range and preserve the share")

        let multiple = Data(#"{"shareRws":["/code","/repos"]}"#.utf8)
        check(
            DockerVMSettings.decode(from: multiple)?.shareRoots == ["/code", "/repos"],
            "multiple live roots decode in order"
        )
        let removedPrimary = Data(#"{"shareRw":null,"shareRws":["/repos"]}"#.utf8)
        let decodedRemoval = DockerVMSettings.decode(from: removedPrimary)
        check(
            decodedRemoval?.shareRoot == nil
                && decodedRemoval?.additionalShareRoots == ["/repos"],
            "removing a primary share does not promote and remap additional roots"
        )

        let partial = Data(#"{"cpus":"invalid","memoryMiB":4096}"#.utf8)
        let fallback = DockerVMSettings(cpus: 4, memoryMiB: 2048)
        check(
            DockerVMSettings.decode(from: partial, fallback: fallback)
                == DockerVMSettings(cpus: 4, memoryMiB: 4096),
            "invalid fields fall back independently"
        )
        check(DockerVMSettings.decode(from: Data("not json".utf8)) == nil,
              "malformed configuration is not treated as loaded")
    }

    static func settingsSavePreservesOtherOptions() throws {
        let existing = Data(#"{"shareRw":"/workspace","custom":{"keep":true}}"#.utf8)
        let encoded = try DockerVMSettings(
            cpus: 6, memoryMiB: 4096, shareRoot: "/workspace",
            additionalShareRoots: ["/repos"]
        ).encoded(preserving: existing)
        let object = try JSONSerialization.jsonObject(with: encoded) as? [String: Any]
        check(object?["cpus"] as? Int == 6, "saved CPU count")
        check(object?["memoryMiB"] as? Int == 4096, "saved memory")
        check(object?["shareRw"] as? String == "/workspace",
              "primary legacy share retains its guest mount path")
        check(object?["shareRws"] as? [String] == ["/repos"],
              "multiple read-write shares survive resource edits")
        let custom = object?["custom"] as? [String: Any]
        check(custom?["keep"] as? Bool == true, "unknown settings survive resource edits")
    }

    static func checkpointControlsFollowContainerState() {
        let running = CheckpointControls(
            isRunning: true, isBusy: false, checkpointName: "before-upgrade"
        )
        check(running.canCreate, "a named checkpoint can be created from a running container")
        check(!running.canRestore, "restore requires a stopped container")

        let stopped = CheckpointControls(
            isRunning: false, isBusy: false, checkpointName: "before-upgrade"
        )
        check(!stopped.canCreate, "create requires a running container")
        check(stopped.canRestore, "a named checkpoint can be restored into a stopped container")

        let blank = CheckpointControls(isRunning: true, isBusy: false, checkpointName: " \n ")
        check(!blank.canCreate, "whitespace-only names are not actionable")
        let busy = CheckpointControls(isRunning: false, isBusy: true, checkpointName: "restore")
        check(!busy.canRestore, "restore is disabled while an operation is in flight")
    }

    static func kubernetesStatusDrivesAvailableActions() throws {
        let stoppedMeta = try JSONDecoder().decode(
            K8sMeta.self,
            from: Data(#"{"phase":"stopped","version":"v1.37.4"}"#.utf8)
        )
        let stopped = K8sStatusPresentation(
            item: Item(key: "k8s", name: "Kubernetes", k8s: stoppedMeta),
            error: nil
        )
        check(stopped.title == "Kubernetes · installed · stopped · k3s v1.37.4",
              "status title reflects installed version and phase")
        check(stopped.canStart && stopped.canManageKubeconfig,
              "stopped cluster offers start and kubeconfig actions")
        check(stopped.symbol == "pause.circle", "stopped cluster uses the pause symbol")

        let disabledMeta = try JSONDecoder().decode(
            K8sMeta.self,
            from: Data(#"{"phase":"disabled"}"#.utf8)
        )
        let disabled = K8sStatusPresentation(
            item: Item(key: "k8s", name: "Kubernetes", k8s: disabledMeta),
            error: nil
        )
        check(disabled.title == "Kubernetes · not installed · not set up",
              "disabled cluster is presented as not configured")
        check(!disabled.canStart && !disabled.canManageKubeconfig,
              "disabled cluster does not offer installed-cluster actions")

        let failed = K8sStatusPresentation(item: nil, error: "VM unavailable")
        check(failed.detail == "VM unavailable", "engine error is shown when no item detail exists")
        check(failed.symbol == "exclamationmark.triangle.fill", "unknown status is visibly unavailable")
    }

    static func kubernetesForwardDefaultsAndLogFiltering() {
        check(
            K8sPorts.numbers(["80/TCP → 8080", "80/UDP", "0/TCP", "70000/TCP", "443/TCP"])
                == [80, 443],
            "service ports are parsed, validated and deduplicated"
        )
        check(K8sPorts.firstFree(from: 8080, taken: [8080, 8081]) == 8082,
              "forward ports skip ports already in use")
        check(K8sPorts.firstFree(from: 80, taken: []) == 1024,
              "forward ports stay above the privileged range")

        let forward = K8sForward(
            localPort: 8080, remotePort: 80, target: "svc/web", namespace: "preview"
        )
        check(forward.url.absoluteString == "http://127.0.0.1:8080",
              "service forward links stay on loopback")
        check(forward.mapping == "127.0.0.1:8080 → svc/web:80",
              "service forward describes the namespace-scoped target")

        let logs = "INFO started\nWARN failed\ninfo ready"
        check(K8sLogText.filtered(logs, query: "warn") == "WARN failed",
              "log filtering is case-insensitive and preserves matching lines")
        check(K8sLogText.matchCount(logs, query: "info") == 2,
              "match count follows the same filter")
        check(K8sLogText.filtered(logs, query: "") == logs,
              "an empty query leaves the bounded log text unchanged")
        let filtered = K8sLogText.result(logs, query: "info")
        check(filtered == K8sLogText.Result(
            text: "INFO started\ninfo ready", matches: 2, lines: 2),
              "filtered result text, count and line total agree")
        let unfiltered = K8sLogText.result("one\n\ntwo\n", query: "")
        check(unfiltered == K8sLogText.Result(text: "one\n\ntwo\n", matches: 0, lines: 2),
              "unfiltered result counts non-empty displayed lines once")
    }

    static func openPortScannerParsesListeningEndpoints() {
        let output = """
        p100
        cnode
        f20
        PTCP
        n127.0.0.1:3000
        f21
        PTCP
        n127.0.0.1:3000
        p200
        cDNS Service
        f8
        PUDP
        n[::1]:5353->8.8.8.8:53
        p300
        cinvalid
        PTCP
        n*:0
        p400
        cbad-port
        PTCP
        n*:65536
        p500
        cprotocol-reset
        n*:8080
        """
        let ports = OpenPortScanner.parse(output)
        check(ports.count == 2, "invalid and duplicate endpoints are discarded")
        check(ports[0] == OpenPort(
            processID: 100,
            processName: "node",
            protocolName: "TCP",
            address: "127.0.0.1",
            port: 3000
        ), "duplicate file descriptors produce one listening endpoint")
        check(ports[1] == OpenPort(
            processID: 200,
            processName: "DNS Service",
            protocolName: "UDP",
            address: "::1",
            port: 5353
        ), "connected UDP uses its local endpoint and keeps IPv6 unambiguous")
        check(ports[1].endpoint == "[::1]:5353",
              "copied IPv6 endpoints use bracket notation")
    }

    static func containerDashboardParsesMetricsAndRuntimeDetails() {
        let stats = ContainerDashboardStats.parse(
            #"{"cpu":"12.50%","memory":"4.1MiB / 1GiB","networkRx":"2.3kB","networkTx":"1.1kB","processes":"7","health":"healthy","restartCount":3}"#
        )
        check(stats?.cpu == "12.50%", "dashboard retains provider-formatted CPU")
        check(stats?.memory == "4.1MiB / 1GiB", "dashboard retains memory usage and limit")
        check(stats?.networkRx == "2.3kB" && stats?.networkTx == "1.1kB",
              "dashboard parses network totals")
        check(stats?.health == "healthy" && stats?.restartCount == 3,
              "dashboard parses Docker health and restart count")
        check(ContainerDashboardStats.parse("not json") == nil,
              "malformed metrics are not presented as valid")

        let details = ContainerRuntimeDetails.parse(
            #"{"State":{"Health":{"Status":"healthy"}},"RestartCount":2}"#
        )
        check(details.health == "healthy" && details.restartCount == 2,
              "runtime inspection details parse nested Docker fields")
    }

    static func containerOperationsAndPauseState() {
        check(ContainerOperations.containerNameProblem("web-1_2.3") == nil,
              "container names accept letters, digits and separators")
        for bad in ["", "-web", "web name", "web/x", String(repeating: "x", count: 129)] {
            check(ContainerOperations.containerNameProblem(bad) != nil,
                  "invalid container name rejected: \(bad)")
        }
        check(ContainerOperations.renameProblem(current: "web", newName: "web") != nil,
              "rename requires a different name")
        check(ContainerOperations.renameProblem(current: "web", newName: "frontend") == nil,
              "rename accepts a valid unused name")

        check(ContainerOperations.resourceLimitsProblem(cpus: 1, memoryMiB: 16) == nil,
              "resource limits accept the minimum values")
        check(ContainerOperations.resourceLimitsProblem(cpus: 64, memoryMiB: 65536) == nil,
              "resource limits accept the maximum values")
        check(ContainerOperations.resourceLimitsProblem(cpus: 0, memoryMiB: 512) != nil,
              "zero CPUs is rejected")
        check(ContainerOperations.resourceLimitsProblem(cpus: 65, memoryMiB: 512) != nil,
              "more than 64 CPUs is rejected")
        check(ContainerOperations.resourceLimitsProblem(cpus: 2, memoryMiB: 15) != nil,
              "less than 16 MiB is rejected")
        check(ContainerOperations.resourceLimitsProblem(cpus: 2, memoryMiB: 65537) != nil,
              "more than 65536 MiB is rejected")

        check(ContainerOperations.imageReferenceProblem("kiln/web:latest") == nil,
              "image references accept repository and tag syntax")
        for bad in ["", "-bad", "bad ref", "bad\nref", String(repeating: "x", count: 257)] {
            check(ContainerOperations.imageReferenceProblem(bad) != nil,
                  "invalid image reference rejected: \(bad)")
        }

        check(ContainerOperations.registryServerProblem("ghcr.io") == nil,
              "registry servers accept a hostname")
        check(ContainerOperations.registryServerProblem("registry.example.com:5000") == nil,
              "registry servers accept a port")
        for bad in ["", "-bad", "https://ghcr.io", "ghcr.io/org", "bad host", "user@host"] {
            check(ContainerOperations.registryServerProblem(bad) != nil,
                  "invalid registry server rejected: \(bad)")
        }
        check(ContainerOperations.registryUsernameProblem("octocat") == nil,
              "registry usernames accept ordinary names")
        for bad in ["", "-bad", "bad user", "bad\nuser"] {
            check(ContainerOperations.registryUsernameProblem(bad) != nil,
                  "invalid registry username rejected: \(bad)")
        }
        check(ContainerOperations.registryPasswordProblem("token") == nil,
              "registry passwords accept tokens")
        for bad in ["", "line\nbreak", "nul\0byte", String(repeating: "x", count: 4097)] {
            check(ContainerOperations.registryPasswordProblem(bad) != nil,
                  "invalid registry password rejected")
        }

        check(ContainerOperations.defaultCommitReference(containerName: "My Web/API")
                == "kiln/my-web-api:latest",
              "commit reference is lowercased and sanitized")
        check(ContainerOperations.defaultCommitReference(containerName: "---")
                == "kiln/container:latest",
              "commit reference falls back when the name has no valid characters")

        let paused = Item(key: "abc", name: "web", source: "alpine", state: "paused")
        let pausedRow = Row(paused)
        check(!pausedRow.running && pausedRow.paused, "paused containers are not marked running")
        check(PendingAction.forAction("pause")?.running == false,
              "pause overlay marks the row stopped")
        check(PendingAction.forAction("unpause")?.running == true,
              "unpause overlay marks the row running")
        check(PendingAction.forAction("rename") == nil, "rename has no lifecycle overlay")

        check(ContainerOperations.imageRowReference(
                name: "alpine:3.20", source: "", key: "abc", runtime: .apple) == "alpine:3.20",
              "Apple image rows use their full name as the reference")
        check(ContainerOperations.imageRowReference(
                name: "nginx", source: "latest", key: "def", runtime: .docker) == "nginx:latest",
              "Docker image rows join repository and tag")
        check(ContainerOperations.imageRowReference(
                name: "<none>", source: "<none>", key: "sha256:abc", runtime: .docker)
                == "sha256:abc",
              "Dangling Docker images fall back to their id")
        check(ContainerOperations.imageRowReference(
                name: "", source: "latest", key: "sha256:def", runtime: .apple) == "sha256:def",
              "Unnamed Apple images fall back to their key")
        check(ContainerOperations.imageTagProblem(source: "kiln/web:latest", target: "kiln/web:v2") == nil,
              "tag accepts a different valid reference")
        check(ContainerOperations.imageTagProblem(source: "kiln/web:latest", target: "kiln/web:latest") != nil,
              "tag rejects an identical reference")
        check(ContainerOperations.imageTagProblem(source: "kiln/web:latest", target: "-bad") != nil,
              "tag rejects an invalid target")

        check(ContainerOperations.stopTimeoutProblem(0) == nil,
              "stop timeout accepts zero seconds")
        check(ContainerOperations.stopTimeoutProblem(300) == nil,
              "stop timeout accepts five minutes")
        check(ContainerOperations.stopTimeoutProblem(-1) != nil,
              "stop timeout rejects negative values")
        check(ContainerOperations.stopTimeoutProblem(301) != nil,
              "stop timeout rejects more than 300 seconds")

        check(ContainerOperations.normalizedKillSignal("sigterm") == "TERM",
              "kill signals normalize case and the SIG prefix")
        check(ContainerOperations.normalizedKillSignal("SIGUSR2") == "USR2",
              "kill signals accept a SIG prefix")
        for bad in ["", "SIG", "9", "KILL;id", "SIGBOGUS"] {
            check(ContainerOperations.normalizedKillSignal(bad) == nil,
                  "invalid kill signal rejected: \(bad)")
        }

        check(Resource.containers.engineResourceKind == "container", "container kind")
        check(Resource.images.engineResourceKind == "image", "image kind")
        check(Resource.networks.engineResourceKind == "network", "network kind")
        check(Resource.volumes.engineResourceKind == "volume", "volume kind")
        for resource in [Resource.pods, .services, .machines] {
            check(resource.engineResourceKind == nil,
                  "non-container resources are not inspectable or prunable: \(resource)")
        }
        check(ResourcePruneKind.allCases.map(\.rawValue) == ["container", "image", "network", "volume"],
              "every per-kind prune maps to an engine resource type")
        for kind in ResourcePruneKind.allCases {
            check(!kind.message.isEmpty && !kind.buttonTitle.isEmpty,
                  "prune confirmation copy is present for \(kind.rawValue)")
        }
    }

    static func runtimeCapabilitiesExplainAppleCommandGaps() throws {
        let reply = try JSONDecoder().decode(Reply.self, from: Data(#"""
        {
          "capabilities": {
            "runtime": "apple",
            "cliVersion": "1.8.0",
            "features": {
              "kubernetes": {
                "available": false,
                "reason": "Kubernetes (k3s) runs only in the Kiln Docker VM; Apple Container has no Kubernetes cluster runtime."
              },
              "pause": {
                "available": false,
                "reason": "Apple Container CLI 1.8.0 has no `container pause` command. Use the Kiln Docker VM."
              },
              "rename": {"available": false}
            }
          }
        }
        """#.utf8))
        guard let capabilities = reply.capabilities else {
            preconditionFailure("capabilities reply should decode")
        }
        check(capabilities.runtime == "apple", "runtime is preserved")
        check(capabilities.cliVersion == "1.8.0", "installed CLI version is preserved")
        check(!capabilities.supports(.pause, on: .apple),
              "Apple CLI 1.8.0 has no pause command")
        check(capabilities.supports(.pause, on: .docker),
              "Docker keeps pause available")
        check(capabilities.unavailableReason(for: .pause, on: .apple)?
                .contains("`container pause`") == true,
              "engine reason names the missing subcommand")
        check(capabilities.unavailableReason(for: .rename, on: .apple)
                == RuntimeFeature.rename.fallbackReason,
              "an omitted capability falls back to the documented gap")
        check(capabilities.unavailableReason(for: .updateLimits, on: .apple)?
                .contains("`container update`") == true,
              "unreported features still explain the missing update command")
        check(capabilities.unavailableReason(for: .pause, on: .docker) == nil,
              "Docker never reports unsupported features")
        check(RuntimeCapabilities.unknown.supports(.kubernetes, on: .apple) == false,
              "an older engine without capabilities still keeps Apple gaps gated")
        check(RuntimeFeature.allCases.contains(.networkConnect)
                && RuntimeFeature.allCases.contains(.networkDisconnect),
              "network attach and detach are tracked separately")
    }

    static func logFrameParserMatchesDecoderSemantics() {
        func decode(_ text: String) -> LogFrame? {
            LogFrameParser.decode(Data(text.utf8))
        }
        check(decode(#"{"line":"hello"}"#) == LogFrame(line: "hello"),
              "line frame")
        check(decode(#"{"line":"a\nb\u00e9\/c"}"#) == LogFrame(line: "a\nbé/c"),
              "escapes and unicode decode like JSONDecoder")
        check(decode(#"{"line":"a","line":"b"}"#) == LogFrame(line: "a"),
              "first duplicate key wins")
        check(decode(#"{"exit":null,"exit":1}"#) == LogFrame(),
              "a later duplicate does not replace an explicit null")
        check(decode(#"{"line":"a","line":1}"#) == LogFrame(line: "a"),
              "later duplicate values are ignored")
        check(decode(#"{"line":1,"line":"a"}"#) == nil,
              "the first duplicate must have the right type")
        check(decode(#"{"error":"boom","code":"invalid","exit":-1}"#)
              == LogFrame(error: "boom", code: "invalid", exit: -1),
              "all fields decode together")
        check(decode(#"{"exit":2147483648}"#) == nil
              && decode(#"{"exit":-2147483649}"#) == nil,
              "out-of-range exit codes reject the frame")
        check(decode(#"{"exit":1e2}"#) == LogFrame(exit: 100)
              && decode(#"{"exit":1.5}"#) == nil,
              "integral exponent values decode and fractions reject")
        check(decode(#"{"out":"aGk="}"#) == LogFrame(),
              "known fields of other frame types are ignored")
        check(decode(#"{"unknown":[1,{"x":true}],"line":"ok"}"#)
              == LogFrame(line: "ok"), "unknown values are discarded")
        check(decode(#"{"unknown":01,"line":"ok"}"#) == LogFrame(line: "ok"),
              "ignored fields use tolerant skipping like JSONDecoder")
        check(decode("{\"\u{FEFF}line\":\"value\"}") == LogFrame()
              && decode(#"{"\uFEFFline":"value"}"#) == LogFrame(),
              "a BOM-prefixed key is not the line field")
        check(decode(#"{"line":"ok",}"#) == LogFrame(line: "ok"),
              "trailing comma accepted")
        check(decode(#"{"line":"ok"} trailing"#) == nil,
              "trailing garbage rejects")
        check(LogFrameParser.decode(Data()) == nil, "empty frame rejects")

        // Direct slice decoding from a read buffer must match whole-Data decode.
        let frame = Data(#"{"line":"slice","error":null,"exit":7}"#.utf8)
        let buffer = Data([0x0A, 0x20]) + frame + Data([0x0A, 0x7D])
        let parsed = buffer.withUnsafeBytes { raw -> LogFrame? in
            let base = raw.bindMemory(to: UInt8.self).baseAddress!
            let bytes = UnsafeBufferPointer(start: base, count: raw.count)
            return LogFrameParser.decode(bytes, from: 2, to: 2 + frame.count)
        }
        check(parsed == LogFrame(line: "slice", exit: 7),
              "slice decoding matches whole frame")
    }

    static func containerBatchActionsValidateWholeSelection() {
        check(
            ContainerBatchAction.problem("start", selectedCount: 3, runningCount: 0) == nil,
            "batch start accepts only a set of stopped containers"
        )
        check(
            ContainerBatchAction.problem("start", selectedCount: 3, runningCount: 1) != nil,
            "batch start refuses a mixed selection instead of partially acting"
        )
        check(
            ContainerBatchAction.problem("restart", selectedCount: 2, runningCount: 2) == nil,
            "batch restart requires all selected containers to be running"
        )
        check(
            ContainerBatchAction.problem("stop", selectedCount: 2, runningCount: 1) != nil,
            "batch stop refuses a mixed selection"
        )
        check(
            ContainerBatchAction.problem("delete", selectedCount: 2, runningCount: 1) == nil,
            "confirmed batch removal can include both running and stopped containers"
        )
    }
}
