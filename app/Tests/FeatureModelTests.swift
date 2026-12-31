import Foundation
import SwiftUI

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
        commandCatalogIntegrityAndShortcuts()
        commandAvailabilityGatesByRuntimeContext()
        commandActionsMapToIntents()
        commandAlternateTitlesAndSurfaces()
        commandSearchNormalizesRanksAndFilters()
        commandPortCommandsArePerSubject()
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

        let fallbackDetails = ContainerRuntimeDetails.parse(
            #"{"State":{"Health":{"Status":null}},"state":{"health":{"status":"unhealthy"}},"RestartCount":null,"restartCount":4}"#
        )
        check(fallbackDetails.health == "unhealthy" && fallbackDetails.restartCount == 4,
              "runtime inspection details skip explicit nulls when checking fallback paths")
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

    // MARK: - Command catalog, commands and search

    static func commandContext(
        runtime: Runtime = .docker,
        page: Resource = .containers,
        busy: Bool = false,
        checkingForUpdates: Bool = false,
        hasSnapshot: Bool = true,
        sidebarVisible: Bool = true,
        subject: CommandSubject? = nil,
        selectedContainerCount: Int = 1,
        blockingSheetPresented: Bool = false,
        paletteVisible: Bool = false,
        capabilities: RuntimeCapabilities = .unknown
    ) -> CommandContext {
        CommandContext(
            runtime: runtime,
            page: page,
            busy: busy,
            checkingForUpdates: checkingForUpdates,
            hasSnapshot: hasSnapshot,
            sidebarVisible: sidebarVisible,
            subject: subject,
            selectedContainerCount: selectedContainerCount,
            blockingSheetPresented: blockingSheetPresented,
            paletteVisible: paletteVisible,
            capabilities: capabilities
        )
    }

    static func commandSubject(
        resource: Resource = .containers,
        name: String = "web",
        key: String = "cid",
        running: Bool = true,
        paused: Bool = false,
        ports: [UInt16] = []
    ) -> CommandSubject {
        let state = paused ? "paused" : (running ? "running" : "stopped")
        let item = Item(key: key, name: name, source: "alpine", state: state)
        let links = ports.map { port in
            PortLink(port: port, url: URL(string: "http://127.0.0.1:\(port)")!)
        }
        return CommandSubject(
            item,
            resource: resource,
            running: running,
            paused: paused,
            ports: links
        )
    }

    static func commandAvailability(
        _ id: CommandID,
        in context: CommandContext
    ) -> CommandAvailability {
        guard let descriptor = CommandCatalog.descriptor(id) else {
            preconditionFailure("missing descriptor for \(id)")
        }
        return descriptor.availability(context)
    }

    static func isUnsupported(
        _ reason: UnavailableReason?,
        _ expected: String
    ) -> Bool {
        if case .unsupported(let actual)? = reason {
            return actual == expected
        }
        return false
    }

    static func describe(_ intent: CommandIntent) -> String {
        switch intent {
        case .none: return "none"
        case .reload: return "reload"
        case .selectPage(let page): return "selectPage:\(page.rawValue)"
        case .setRuntime(let runtime): return "setRuntime:\(runtime.rawValue)"
        case .toggleSidebar: return "toggleSidebar"
        case .showPalette: return "showPalette"
        case .newItem: return "newItem"
        case .openRunSheet(let reference): return "openRunSheet:\(reference)"
        case .openCreateSheet(let resource):
            return "openCreateSheet:\(resource.rawValue)"
        case .openCompose: return "openCompose"
        case .openConsole(let item): return "openConsole:\(item.key)"
        case .openLogs(let item): return "openLogs:\(item.key)"
        case .liveStats(let item): return "liveStats:\(item.key)"
        case .openRenameSheet(let item): return "openRenameSheet:\(item.key)"
        case .openLimitsSheet(let item): return "openLimitsSheet:\(item.key)"
        case .openCommitSheet(let item): return "openCommitSheet:\(item.key)"
        case .openStopTimeoutSheet(let item):
            return "openStopTimeoutSheet:\(item.key)"
        case .openKillSheet(let item): return "openKillSheet:\(item.key)"
        case .openTagSheet(let item): return "openTagSheet:\(item.key)"
        case .openPushSheet(let item): return "openPushSheet:\(item.key)"
        case .openNetworkAttach(let item, let connect):
            return "openNetworkAttach:\(item.key):\(connect)"
        case .openRegistryLogin: return "openRegistryLogin"
        case .openRegistryLogout: return "openRegistryLogout"
        case .copy(let text): return "copy:\(text)"
        case .open(let url): return "open:\(url.absoluteString)"
        case .checkForUpdates: return "checkForUpdates"
        case .storage: return "storage"
        case .startRuntime: return "startRuntime"
        case .resourceUsage: return "resourceUsage"
        case .confirmStopRuntime: return "confirmStopRuntime"
        case .confirmRemoval(let request):
            return "confirmRemoval:\(request.kind):\(request.item.key)"
        case .batchAction(let verb): return "batchAction:\(verb)"
        case .engine(let caption, let arguments):
            return "engine:\(caption):\(arguments.joined(separator: ","))"
        }
    }

    static func invoke(
        _ id: CommandID,
        subject: CommandSubject? = nil,
        context: CommandContext = commandContext()
    ) -> String {
        guard let descriptor = CommandCatalog.descriptor(id) else {
            preconditionFailure("missing descriptor for \(id)")
        }
        let invocation = CommandInvocation(id: id, subject: subject)
        return describe(descriptor.action(invocation, context.focusing(subject)))
    }

    static func commandCatalogIntegrityAndShortcuts() {
        let all = CommandCatalog.all
        check(all.count == 49, "catalog size is stable: \(all.count)")
        check(Set(all.map(\.id)).count == all.count, "command ids are unique")
        for descriptor in all {
            check(!descriptor.title.isEmpty, "title present for \(descriptor.id)")
            check(!descriptor.subtitle.isEmpty, "subtitle present for \(descriptor.id)")
            check(!descriptor.keywords.isEmpty, "keywords present for \(descriptor.id)")
            check(!descriptor.symbol.isEmpty, "symbol present for \(descriptor.id)")
            check(
                descriptor.normalizedTitle == CommandSearch.normalize(descriptor.title),
                "normalized title is precomputed for \(descriptor.id)"
            )
            check(
                descriptor.normalizedSubtitle == CommandSearch.normalize(descriptor.subtitle),
                "normalized subtitle is precomputed for \(descriptor.id)"
            )
            check(
                CommandCatalog.descriptor(descriptor.id)?.id == descriptor.id,
                "descriptor lookup round-trips for \(descriptor.id)"
            )
            if descriptor.impact == .destructive {
                check(
                    descriptor.menuRole == .destructive,
                    "destructive commands use the destructive menu role"
                )
            } else {
                check(descriptor.menuRole == nil, "default menu role is nil")
            }
        }
        let destructive: Set<CommandID> = [.stopRuntime, .killItem, .removeItem, .batchDelete]
        check(
            Set(all.filter { $0.impact == .destructive }.map(\.id)) == destructive,
            "only the confirmed destructive commands are marked destructive"
        )

        let shortcuts = all.compactMap(\.shortcut)
        let shortcutKeys = Set(shortcuts.map { "\($0.key)|\($0.modifiers.rawValue)" })
        check(shortcutKeys.count == shortcuts.count, "command shortcuts are unique")

        let refresh = CommandShortcut(key: "r", modifiers: .command)
        check(refresh.glyphs == "⌘R", "command glyph")
        check(refresh.spoken == "Command R", "spoken shortcut")
        check(refresh.keyEquivalent == KeyEquivalent("r"), "key equivalent")
        check(refresh.keyboardShortcut.modifiers == .command, "keyboard shortcut modifiers")

        let full = CommandShortcut(
            key: "x",
            modifiers: [.control, .option, .shift, .command]
        )
        check(full.glyphs == "⌃⌥⇧⌘X", "modifier glyph order")
        check(
            full.spoken == "Control Option Shift Command X",
            "spoken modifier order"
        )
        let delete = CommandShortcut(key: "\u{8}", modifiers: .command)
        check(delete.glyphs == "⌘⌫", "delete glyph")
        check(delete.spoken == "Command Delete", "spoken delete")

        let refreshDescriptor = CommandCatalog.descriptor(.refresh)!
        check(refreshDescriptor.helpText(.available) == "Refresh (⌘R)", "shortcut help")
        check(
            refreshDescriptor.helpText(.unavailable(.busy))
                == "Refresh unavailable. Another action is running.",
            "unavailable help explains the reason"
        )
        let startDescriptor = CommandCatalog.descriptor(.startItem)!
        check(startDescriptor.helpText(.available) == "Start", "plain help without shortcut")
        check(
            UnavailableReason.unsupported("Missing subcommand").explanation
                == "Missing subcommand",
            "capability reason is surfaced"
        )
        check(
            UnavailableReason.requiresDocker.explanation
                == "Switch to the Kiln Docker VM.",
            "Docker requirement explanation"
        )
        check(
            UnavailableReason.sheetPresented.explanation
                == "Finish or close the current sheet first.",
            "sheet explanation"
        )
        check(
            UnavailableReason.runtimeNotRunning.explanation
                == "Start the runtime first.",
            "runtime state explanation"
        )

        check(
            CommandCategory.allCases.map(\.title)
                == ["Runtime", "Navigation", "Selection", "Creation", "Updates"],
            "category titles and order"
        )
        for (index, category) in CommandCategory.allCases.enumerated() {
            check(category.index == index, "category index matches declaration order")
        }
    }

    static func commandAvailabilityGatesByRuntimeContext() {
        let running = commandSubject(running: true)
        let stopped = commandSubject(running: false)
        let paused = commandSubject(running: false, paused: true)
        let image = commandSubject(resource: .images, key: "img", running: true)
        let volume = commandSubject(resource: .volumes, key: "vol", running: true)
        let network = commandSubject(resource: .networks, key: "net", running: true)
        let pod = commandSubject(resource: .pods, key: "pod", running: true)

        // Idle commands take only busy into account.
        check(commandAvailability(.refresh, in: commandContext()) == .available,
              "refresh is available")
        check(
            commandAvailability(.refresh, in: commandContext(busy: true))
                == .unavailable(.busy),
            "busy gates idle commands"
        )
        check(
            commandAvailability(
                .checkForUpdates,
                in: commandContext(busy: true, checkingForUpdates: true)
            ) == .unavailable(.checkingForUpdates),
            "update check state takes precedence over busy"
        )

        // Only one runtime power action applies at a time.
        check(
            commandAvailability(.startRuntime, in: commandContext(hasSnapshot: true))
                == .unavailable(.alreadyActive),
            "start runtime is unavailable while connected"
        )
        check(
            commandAvailability(.startRuntime, in: commandContext(hasSnapshot: false))
                == .available,
            "start runtime is available when stopped"
        )
        check(
            commandAvailability(.stopRuntime, in: commandContext(hasSnapshot: false))
                == .unavailable(.runtimeNotRunning),
            "stop runtime requires a running runtime"
        )
        check(
            commandAvailability(.stopRuntime, in: commandContext(hasSnapshot: true))
                == .available,
            "stop runtime is available while connected"
        )
        check(
            commandAvailability(.stopRuntime, in: commandContext(busy: true, hasSnapshot: true))
                == .unavailable(.busy),
            "busy takes precedence over runtime state"
        )

        check(commandAvailability(.openCompose, in: commandContext()) == .available,
              "compose requires Docker")
        check(
            commandAvailability(.openCompose, in: commandContext(runtime: .apple))
                == .unavailable(.requiresDocker),
            "compose explains the Docker requirement on Apple"
        )
        check(
            commandAvailability(
                .openCompose,
                in: commandContext(runtime: .apple, busy: true)
            ) == .unavailable(.busy),
            "busy precedes runtime requirement"
        )
        check(
            commandAvailability(
                .useAppleRuntime,
                in: commandContext(runtime: .apple)
            ) == .unavailable(.alreadyActive),
            "Apple runtime switch is disabled when already active"
        )
        check(commandAvailability(.useAppleRuntime, in: commandContext()) == .available,
              "Apple runtime switch is available from Docker")
        check(
            commandAvailability(
                .useDockerRuntime,
                in: commandContext(runtime: .docker)
            ) == .unavailable(.alreadyActive),
            "Docker runtime switch is disabled when already active"
        )

        // Page navigation and Kubernetes capability gating.
        check(
            commandAvailability(.page(.containers), in: commandContext())
                == .unavailable(.alreadyActive),
            "current page is already active"
        )
        check(commandAvailability(.page(.images), in: commandContext()) == .available,
              "other pages are available")
        check(commandAvailability(.page(.pods), in: commandContext()) == .available,
              "Docker exposes Kubernetes pages")
        let kubernetesApple = commandAvailability(
            .page(.pods),
            in: commandContext(runtime: .apple)
        )
        check(
            kubernetesApple == .unavailable(.unsupported(RuntimeFeature.kubernetes.fallbackReason)),
            "Apple gates the Kubernetes page with its capability reason"
        )
        let supported = RuntimeCapabilities(
            runtime: "apple",
            cliVersion: "1.8.0",
            features: ["kubernetes": FeatureCapability(available: true, reason: nil)]
        )
        check(
            commandAvailability(
                .page(.services),
                in: commandContext(runtime: .apple, capabilities: supported)
            ) == .available,
            "reported capability unlocks the page"
        )
        check(
            commandAvailability(.page(.images), in: commandContext(busy: true))
                == .unavailable(.busy),
            "page navigation is gated by busy"
        )

        // Palette and sheet gating.
        check(commandAvailability(.openPalette, in: commandContext()) == .available,
              "palette can open")
        check(
            commandAvailability(
                .openPalette,
                in: commandContext(paletteVisible: true)
            ) == .unavailable(.alreadyActive),
            "palette cannot open twice"
        )
        check(
            commandAvailability(
                .openPalette,
                in: commandContext(blockingSheetPresented: true)
            ) == .unavailable(.sheetPresented),
            "blocking sheet prevents another sheet"
        )
        check(
            commandAvailability(
                .openPalette,
                in: commandContext(blockingSheetPresented: true, paletteVisible: true)
            ) == .unavailable(.alreadyActive),
            "palette visibility is checked before sheets"
        )
        check(
            commandAvailability(
                .resourceUsage,
                in: commandContext(page: .images)
            ) == .unavailable(.notAContainer),
            "usage is only on the container page"
        )
        check(
            commandAvailability(
                .resourceUsage,
                in: commandContext(hasSnapshot: false)
            ) == .unavailable(.noSnapshot),
            "usage requires a snapshot"
        )
        check(commandAvailability(.newItem, in: commandContext()) == .available,
              "new item is available")
        check(
            commandAvailability(
                .newItem,
                in: commandContext(blockingSheetPresented: true)
            ) == .unavailable(.sheetPresented),
            "new item is blocked by a presented sheet"
        )
        check(
            commandAvailability(.newItem, in: commandContext(busy: true))
                == .unavailable(.busy),
            "new item is blocked while busy"
        )

        // Container lifecycle availability.
        check(
            commandAvailability(.startItem, in: commandContext(subject: stopped))
                == .available,
            "start requires a stopped container"
        )
        check(
            commandAvailability(.startItem, in: commandContext(subject: running))
                == .unavailable(.containerAlreadyRunning),
            "start rejects a running container"
        )
        check(
            commandAvailability(.startItem, in: commandContext(subject: paused))
                == .unavailable(.containerPaused),
            "start rejects a paused container"
        )
        check(
            commandAvailability(.startItem, in: commandContext(subject: image))
                == .unavailable(.notAContainer),
            "start rejects non-containers"
        )
        check(
            commandAvailability(.startItem, in: commandContext())
                == .unavailable(.noSelection),
            "start requires a selection"
        )
        check(
            commandAvailability(.stopItem, in: commandContext(subject: running))
                == .available,
            "stop requires a running container"
        )
        check(
            commandAvailability(.stopItem, in: commandContext(subject: stopped))
                == .unavailable(.containerNotRunning),
            "stop rejects a stopped container"
        )
        check(
            commandAvailability(.stopItem, in: commandContext(subject: paused))
                == .unavailable(.containerNotRunning),
            "stop rejects a paused container"
        )
        check(
            commandAvailability(.stopItem, in: commandContext(subject: image))
                == .unavailable(.notAContainer),
            "stop rejects non-containers before lifecycle state"
        )
        for id in [CommandID.restartItem, .stopWithTimeout, .killItem, .openShell, .liveStats] {
            check(
                commandAvailability(id, in: commandContext(subject: running))
                    == .available,
                "running-container action available: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext(subject: stopped))
                    == .unavailable(.containerNotRunning),
                "running-container action requires running: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext(subject: paused))
                    == .unavailable(.containerNotRunning),
                "running-container action rejects paused: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext(busy: true, subject: running))
                    == .unavailable(.busy),
                "running-container action is busy gated: \(id)"
            )
        }

        check(
            commandAvailability(.commitItem, in: commandContext(subject: stopped))
                == .available,
            "commit accepts stopped containers"
        )
        check(
            commandAvailability(.commitItem, in: commandContext(subject: image))
                == .unavailable(.notAContainer),
            "commit rejects non-containers"
        )
        check(
            commandAvailability(.commitItem, in: commandContext())
                == .unavailable(.noSelection),
            "commit requires a selection"
        )
        for id in [CommandID.showLogs, .copyID, .openPrimary] {
            check(
                commandAvailability(id, in: commandContext(subject: volume)) == .available,
                "subject action works for any resource: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext()) == .unavailable(.noSelection),
                "subject action requires a selection: \(id)"
            )
        }
        check(
            commandAvailability(.showLogs, in: commandContext(busy: true, subject: running))
                == .unavailable(.busy),
            "logs respect busy"
        )
        check(
            commandAvailability(.inspectItem, in: commandContext(subject: volume))
                == .available,
            "volumes are inspectable"
        )
        check(
            commandAvailability(.inspectItem, in: commandContext(subject: pod))
                == .unavailable(.notInspectable),
            "pods are not inspectable"
        )
        check(
            commandAvailability(.inspectItem, in: commandContext(busy: true, subject: running))
                == .unavailable(.busy),
            "inspect respects busy"
        )
        for id in [CommandID.tagImage, .pushImage] {
            check(
                commandAvailability(id, in: commandContext(subject: image)) == .available,
                "image action available: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext(subject: running))
                    == .unavailable(.notAnImage),
                "image action rejects non-images: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext()) == .unavailable(.noSelection),
                "image action requires a selection: \(id)"
            )
        }

        check(commandAvailability(.removeItem, in: commandContext(subject: volume)) == .available,
              "remove works for any selected resource")
        check(
            commandAvailability(.removeItem, in: commandContext(busy: true, subject: volume))
                == .unavailable(.busy),
            "remove respects busy"
        )
        check(
            commandAvailability(
                .removeItem,
                in: commandContext(subject: volume, blockingSheetPresented: true)
            ) == .unavailable(.sheetPresented),
            "remove is blocked by a presented sheet"
        )
        check(
            commandAvailability(
                .removeItem,
                in: commandContext(busy: true, blockingSheetPresented: true)
            ) == .unavailable(.busy),
            "remove checks busy before sheet state"
        )
        check(commandAvailability(.removeItem, in: commandContext()) == .unavailable(.noSelection),
              "remove requires a selection")

        let imagePage = commandContext(page: .images, subject: image)
        check(
            commandAvailability(.runImage, in: imagePage) == .available,
            "run image is available on the images page"
        )
        check(
            commandAvailability(
                .runImage,
                in: commandContext(page: .containers, subject: image)
            ) == .unavailable(.notAnImage),
            "run image requires the images page"
        )
        check(
            commandAvailability(
                .runImage,
                in: commandContext(page: .images)
            ) == .unavailable(.noSelection),
            "run image requires an image selection"
        )
        check(
            commandAvailability(
                .runImage,
                in: commandContext(page: .images, busy: true, subject: image)
            ) == .unavailable(.busy),
            "run image respects busy"
        )

        // Apple capability gating for pause, rename, limits and networks.
        for id in [CommandID.pauseItem, .unpauseItem] {
            let reason = id == .pauseItem
                ? RuntimeFeature.pause.fallbackReason
                : RuntimeFeature.unpause.fallbackReason
            let result = commandAvailability(
                id,
                in: commandContext(runtime: .apple, subject: running)
            )
            if case .unavailable(let reasonValue) = result {
                check(isUnsupported(reasonValue, reason), "Apple pause gap reason: \(id)")
            } else {
                check(false, "Apple pause gap should be unavailable: \(id)")
            }
            check(
                commandAvailability(
                    id,
                    in: commandContext(runtime: .apple, busy: true, subject: running)
                ) == .unavailable(.busy),
                "busy precedes the Apple capability gap: \(id)"
            )
        }
        check(
            commandAvailability(.pauseItem, in: commandContext(subject: running))
                == .available,
            "Docker pause is available on a running container"
        )
        check(
            commandAvailability(.pauseItem, in: commandContext(subject: paused))
                == .unavailable(.containerAlreadyPaused),
            "pause rejects an already paused container"
        )
        check(
            commandAvailability(.pauseItem, in: commandContext(subject: stopped))
                == .unavailable(.containerNotRunning),
            "pause requires a running container"
        )
        check(
            commandAvailability(.unpauseItem, in: commandContext(subject: paused))
                == .available,
            "unpause requires a paused container"
        )
        check(
            commandAvailability(.unpauseItem, in: commandContext(subject: running))
                == .unavailable(.containerNotPaused),
            "unpause rejects a running container"
        )

        for id in [CommandID.renameItem, .editLimits] {
            let feature: RuntimeFeature = id == .renameItem ? .rename : .updateLimits
            let apple = commandAvailability(
                id,
                in: commandContext(runtime: .apple, subject: running)
            )
            if case .unavailable(let reason) = apple {
                check(
                    isUnsupported(reason, feature.fallbackReason),
                    "Apple feature gap reason: \(id)"
                )
            } else {
                check(false, "Apple feature gap should be unavailable: \(id)")
            }
            check(
                commandAvailability(id, in: commandContext(subject: paused)) == .available,
                "Docker feature accepts paused containers: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext(subject: image))
                    == .unavailable(.notAContainer),
                "Docker feature requires a container: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext()) == .unavailable(.noSelection),
                "Docker feature requires a selection: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext(busy: true, subject: running))
                    == .unavailable(.busy),
                "Docker feature respects busy: \(id)"
            )
        }

        for id in [CommandID.connectNetwork, .disconnectNetwork] {
            let feature: RuntimeFeature = id == .connectNetwork
                ? .networkConnect
                : .networkDisconnect
            check(
                commandAvailability(id, in: commandContext(subject: network)) == .available,
                "network action available on a network: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext(subject: running))
                    == .unavailable(.notANetwork),
                "network action rejects non-networks: \(id)"
            )
            check(
                commandAvailability(id, in: commandContext()) == .unavailable(.noSelection),
                "network action requires a selection: \(id)"
            )
            let apple = commandAvailability(
                id,
                in: commandContext(runtime: .apple, subject: network)
            )
            if case .unavailable(let reason) = apple {
                check(
                    isUnsupported(reason, feature.fallbackReason),
                    "Apple network gap reason: \(id)"
                )
            } else {
                check(false, "Apple network gap should be unavailable: \(id)")
            }
            check(
                commandAvailability(
                    id,
                    in: commandContext(runtime: .apple, busy: true, subject: network)
                ) == .unavailable(.busy),
                "busy precedes the Apple network gap: \(id)"
            )
        }

        let customApple = RuntimeCapabilities(
            runtime: "apple",
            cliVersion: "1.8.0",
            features: [
                "rename": FeatureCapability(available: false, reason: "Missing rename subcommand"),
                "pause": FeatureCapability(available: false, reason: ""),
                "unpause": FeatureCapability(available: true, reason: nil),
                "updateLimits": FeatureCapability(available: true, reason: "ignored"),
            ]
        )
        let appleContext = commandContext(
            runtime: .apple,
            subject: commandSubject(running: false, paused: true),
            capabilities: customApple
        )
        if case .unavailable(let renameReason) = commandAvailability(.renameItem, in: appleContext) {
            check(
                isUnsupported(renameReason, "Missing rename subcommand"),
                "engine-provided reason overrides the fallback"
            )
        } else {
            check(false, "custom Apple rename gap should be unavailable")
        }
        if case .unavailable(let pauseReason) = commandAvailability(.pauseItem, in: appleContext) {
            check(
                isUnsupported(pauseReason, RuntimeFeature.pause.fallbackReason),
                "an empty capability reason falls back to the documented gap"
            )
        } else {
            check(false, "empty Apple pause reason should still be unavailable")
        }
        check(
            commandAvailability(.unpauseItem, in: appleContext) == .available,
            "an explicitly available Apple capability unlocks the command"
        )
        check(
            commandAvailability(.editLimits, in: appleContext) == .available,
            "an available reason string does not block the command"
        )

        // Batch descriptors.
        for id in [CommandID.batchStart, .batchStop, .batchRestart, .batchDelete] {
            check(
                commandAvailability(
                    id,
                    in: commandContext(page: .containers, selectedContainerCount: 2)
                ) == .available,
                "batch action requires a multi-container selection: \(id)"
            )
            check(
                commandAvailability(
                    id,
                    in: commandContext(page: .containers, selectedContainerCount: 1)
                ) == .unavailable(.noSelection),
                "batch action rejects a single selection: \(id)"
            )
            check(
                commandAvailability(
                    id,
                    in: commandContext(page: .images, selectedContainerCount: 2)
                ) == .unavailable(.noSelection),
                "batch action requires the container page: \(id)"
            )
            check(
                commandAvailability(
                    id,
                    in: commandContext(
                        page: .containers,
                        busy: true,
                        selectedContainerCount: 2
                    )
                ) == .unavailable(.busy),
                "batch action respects busy: \(id)"
            )
        }
    }

    static func commandActionsMapToIntents() {
        let base = commandContext()
        let running = commandSubject(name: "web", key: "cid", running: true)
        let stopped = commandSubject(name: "web", key: "cid", running: false)
        let image = commandSubject(
            resource: .images,
            name: "alpine:3.20",
            key: "sha256:abc",
            running: false
        )
        let volume = commandSubject(
            resource: .volumes,
            name: "data",
            key: "vol",
            running: false
        )
        let pod = commandSubject(resource: .pods, name: "pod-1", key: "pod", running: true)

        check(invoke(.refresh) == "reload", "refresh reloads")
        check(invoke(.storage) == "storage", "storage opens usage")
        check(invoke(.startRuntime) == "startRuntime", "start runtime")
        check(invoke(.stopRuntime) == "confirmStopRuntime", "stop runtime asks confirmation")
        check(invoke(.resourceUsage) == "resourceUsage", "resource usage")
        check(invoke(.checkForUpdates) == "checkForUpdates", "update check")
        check(invoke(.openCompose) == "openCompose", "compose sheet")
        check(invoke(.registryLogin) == "openRegistryLogin", "registry login")
        check(invoke(.registryLogout) == "openRegistryLogout", "registry logout")
        check(invoke(.useAppleRuntime) == "setRuntime:apple", "switch to Apple")
        check(invoke(.useDockerRuntime) == "setRuntime:docker", "switch to Docker")
        check(invoke(.page(.volumes)) == "selectPage:volumes", "navigate to a page")
        check(invoke(.toggleSidebar) == "toggleSidebar", "toggle sidebar")
        check(invoke(.openPalette) == "showPalette", "open palette")
        check(invoke(.newItem) == "newItem", "new item sheet")
        check(invoke(.createNetwork) == "openCreateSheet:networks", "create network")
        check(invoke(.createVolume) == "openCreateSheet:volumes", "create volume")

        check(
            invoke(.runImage, subject: image, context: commandContext(runtime: .apple))
                == "openRunSheet:alpine:3.20",
            "Apple runs images by name"
        )
        check(
            invoke(.runImage, subject: image, context: commandContext(runtime: .docker))
                == "openRunSheet:sha256:abc",
            "Docker runs images by id"
        )
        check(
            invoke(.runImage, subject: nil, context: commandContext(page: .images)) == "none",
            "run image without a subject is a no-op"
        )

        check(invoke(.startItem, subject: stopped) == "engine:web:start,cid",
              "start runs the engine verb")
        check(invoke(.stopItem, subject: running) == "engine:web:stop,cid",
              "stop runs the engine verb")
        check(invoke(.restartItem, subject: running) == "engine:web:restart,cid",
              "restart runs the engine verb")
        check(invoke(.pauseItem, subject: running) == "engine:web:pause,cid",
              "pause runs the engine verb")
        check(invoke(.unpauseItem, subject: running) == "engine:web:unpause,cid",
              "unpause runs the engine verb")
        check(invoke(.stopWithTimeout, subject: running) == "openStopTimeoutSheet:cid",
              "stop timeout opens its sheet")
        check(invoke(.killItem, subject: running) == "openKillSheet:cid", "kill opens its sheet")
        check(invoke(.renameItem, subject: running) == "openRenameSheet:cid",
              "rename opens its sheet")
        check(invoke(.editLimits, subject: running) == "openLimitsSheet:cid",
              "limits opens its sheet")
        check(invoke(.commitItem, subject: running) == "openCommitSheet:cid",
              "commit opens its sheet")
        check(
            invoke(.connectNetwork, subject: running) == "openNetworkAttach:cid:true",
            "connect network opens attach sheet in connect mode"
        )
        check(
            invoke(.disconnectNetwork, subject: running) == "openNetworkAttach:cid:false",
            "disconnect network opens attach sheet in detach mode"
        )
        check(invoke(.openShell, subject: running) == "openConsole:cid",
              "shell opens a console")
        check(invoke(.liveStats, subject: running) == "liveStats:cid", "live stats")
        check(invoke(.showLogs, subject: running) == "openLogs:cid", "logs")
        check(invoke(.copyID, subject: running) == "copy:cid", "copy id")
        check(invoke(.tagImage, subject: image) == "openTagSheet:sha256:abc",
              "tag opens its sheet")
        check(invoke(.pushImage, subject: image) == "openPushSheet:sha256:abc",
              "push opens its sheet")
        check(
            invoke(.inspectItem, subject: running)
                == "engine:Inspect:inspect-resource,container,cid",
            "inspect dispatches the resource kind and id"
        )
        check(
            invoke(.inspectItem, subject: image)
                == "engine:Inspect:inspect-resource,image,sha256:abc",
            "image inspect uses its own kind"
        )
        check(invoke(.inspectItem, subject: pod) == "none",
              "non-inspectable resources produce no action")
        check(invoke(.removeItem, subject: running) == "confirmRemoval:container:cid",
              "remove asks confirmation")
        check(invoke(.removeItem, subject: volume) == "confirmRemoval:volume:vol",
              "volume removal asks confirmation")

        let removal = CommandCatalog.descriptor(.removeItem)!.action(
            CommandInvocation(id: .removeItem, subject: volume),
            base.focusing(volume)
        )
        if case .confirmRemoval(let request) = removal {
            check(request.actionTitle == "Delete Volume and Data",
                  "volume removal title names data loss")
            check(request.item.key == "vol", "removal keeps the item")
        } else {
            check(false, "remove item should request confirmation")
        }

        check(invoke(.openPrimary, subject: running) == "openConsole:cid",
              "primary action opens console for a running container")
        check(invoke(.openPrimary, subject: stopped) == "openLogs:cid",
              "primary action shows logs for a stopped container")
        check(invoke(.openPrimary, subject: nil) == "none",
              "primary action without a subject is a no-op")

        for (id, verb) in [
            (CommandID.batchStart, "start"),
            (.batchStop, "stop"),
            (.batchRestart, "restart"),
            (.batchDelete, "delete"),
        ] {
            check(
                invoke(
                    id,
                    context: commandContext(page: .containers, selectedContainerCount: 2)
                ) == "batchAction:\(verb)",
                "batch action dispatches verb: \(verb)"
            )
        }
    }

    static func commandAlternateTitlesAndSurfaces() {
        let shown = commandContext(sidebarVisible: true)
        let hidden = commandContext(sidebarVisible: false)
        let toggle = CommandCatalog.descriptor(.toggleSidebar)!
        check(toggle.title == "Show/Hide Sidebar", "toggle keeps stable identity")
        check(toggle.resolvedTitle(in: shown) == "Hide Sidebar", "sidebar shown offers hide")
        check(toggle.resolvedTitle(in: hidden) == "Show Sidebar", "sidebar hidden offers show")

        let remove = CommandCatalog.descriptor(.removeItem)!
        check(remove.title == "Remove…", "remove keeps stable identity")
        check(remove.resolvedTitle(in: commandContext()) == "Remove Selected…",
              "remove without a selection uses the fallback title")
        let container = commandSubject(name: "web", key: "cid")
        check(remove.resolvedTitle(in: commandContext().focusing(container)) == "Remove web…",
              "container removal names the item")
        let volume = commandSubject(resource: .volumes, name: "data", key: "vol")
        check(
            remove.resolvedTitle(in: commandContext().focusing(volume))
                == "Delete Volume and Data…",
            "volume removal names data deletion"
        )
        check(CommandCatalog.descriptor(.refresh)!.resolvedTitle(in: commandContext())
                == "Refresh",
              "descriptors without alternateTitle keep their title")

        let menu = CommandCatalog.commands(on: .menu)
        check(menu.allSatisfy { $0.surfaces.contains(.menu) }, "menu filters surfaces")
        check(menu.contains { $0.id == .removeItem }, "menu includes remove")
        check(!menu.contains { $0.id == .startItem }, "menu excludes per-row start")
        check(menu.contains { $0.id == .checkForUpdates }, "menu includes update check")
        check(menu.contains { $0.id == .newItem }, "menu includes new item")

        let toolbar = CommandCatalog.commands(on: .toolbar)
        check(toolbar.allSatisfy { $0.surfaces.contains(.toolbar) }, "toolbar filters surfaces")
        check(toolbar.contains { $0.id == .refresh }, "toolbar includes refresh")
        check(toolbar.contains { $0.id == .resourceUsage }, "toolbar includes usage")
        check(toolbar.contains { $0.id == .newItem }, "toolbar includes new item")
        check(!toolbar.contains { $0.id == .startItem }, "toolbar excludes per-row start")

        let palette = CommandCatalog.commands(on: .palette)
        check(palette.allSatisfy { $0.surfaces.contains(.palette) }, "palette filters surfaces")
        check(palette.contains { $0.id == .startItem }, "palette includes per-row start")
        check(palette.contains { $0.id == .batchStart }, "palette includes batch actions")
        check(palette.contains { $0.id == .useAppleRuntime }, "palette includes runtime switch")

        let library = CommandCatalog.commands(on: .library)
        check(library.allSatisfy { $0.surfaces.contains(.library) },
              "library filters surfaces")
        check(library.contains { $0.id == .removeItem }, "library includes remove")
        check(!library.contains { $0.id == .openShell }, "library excludes per-row shell")

        let contextMenu = CommandCatalog.commands(on: .contextMenu)
        check(contextMenu.allSatisfy { $0.surfaces.contains(.contextMenu) },
              "context menu filters surfaces")
        check(contextMenu.contains { $0.id == .openShell }, "context menu includes shell")
        check(!contextMenu.contains { $0.id == .refresh }, "context menu excludes refresh")
    }

    static func commandSearchNormalizesRanksAndFilters() {
        check(CommandSearch.normalize("Café") == "cafe", "search folds case and accents")
        check(CommandSearch.normalize("ÜBER") == "uber", "search folds uppercase diacritics")
        check(CommandSearch.normalize("Ready") == "ready", "search folds ASCII case")

        let context = commandContext(subject: commandSubject(running: true))
        let descriptors = CommandCatalog.all
        let ordered = CommandSearch.results(query: "   ", descriptors: descriptors, context: context)
        check(ordered.count == descriptors.count,
              "blank query returns every command in display order")
        for (lhs, rhs) in zip(ordered, ordered.dropFirst()) {
            if lhs.isAvailable != rhs.isAvailable {
                check(lhs.isAvailable, "available results precede unavailable results")
            } else if lhs.descriptor.category != rhs.descriptor.category {
                check(
                    lhs.descriptor.category.index <= rhs.descriptor.category.index,
                    "results follow category order"
                )
            } else {
                check(
                    lhs.descriptor.title.localizedCaseInsensitiveCompare(rhs.descriptor.title)
                        != .orderedDescending,
                    "results are sorted by title within a category"
                )
            }
        }

        let refresh = CommandSearch.results(
            query: "REFRESH",
            descriptors: descriptors,
            context: context
        )
        check(refresh.first?.id == .refresh, "exact title match ranks first")
        check(refresh.allSatisfy { $0.descriptor.availability(context).isAvailable },
              "availability is evaluated on each result")

        let shutdown = CommandSearch.results(
            query: "shutdown",
            descriptors: descriptors,
            context: context
        )
        check(shutdown.first?.id == .stopRuntime, "keyword match prefers the runtime category")
        check(shutdown.contains { $0.id == .stopWithTimeout },
              "keyword search finds all matching commands")

        let volume = CommandSearch.results(
            query: "new volume",
            descriptors: descriptors,
            context: context
        )
        check(volume.first?.id == .createVolume, "all query tokens must match and rank first")
        check(volume.contains { $0.id == .createVolume }, "multi-token query finds create volume")

        let subsequence = CommandSearch.results(
            query: "rfsh",
            descriptors: descriptors,
            context: context
        )
        check(subsequence.contains { $0.id == .refresh },
              "fuzzy subsequence matching finds refresh")

        check(
            CommandSearch.results(
                query: "zzzzzz",
                descriptors: descriptors,
                context: context
            ).isEmpty,
            "non-matching query returns nothing"
        )
        check(
            CommandSearch.results(
                query: "refresh zzz",
                descriptors: descriptors,
                context: context
            ).isEmpty,
            "one missing token excludes the command"
        )

        let synthetic: (CommandID, CommandCategory, CommandAvailability) -> CommandDescriptor = {
            id, category, availability in
            CommandDescriptor(
                id: id,
                title: "Test Action",
                subtitle: "Runs a synthetic action",
                keywords: ["same"],
                category: category,
                shortcut: nil,
                symbol: "star",
                impact: .none,
                surfaces: [.palette],
                availability: { _ in availability },
                action: { _, _ in .none }
            )
        }
        let ranked = CommandSearch.results(
            query: "test",
            descriptors: [
                synthetic(.storage, .selection, .unavailable(.busy)),
                synthetic(.refresh, .selection, .available),
            ],
            context: commandContext()
        )
        check(ranked.count == 2, "unavailable matches remain searchable")
        check(ranked.first?.id == .refresh, "available commands rank before unavailable ones")

        let byCategory = CommandSearch.results(
            query: "test",
            descriptors: [
                synthetic(.storage, .creation, .available),
                synthetic(.refresh, .runtime, .available),
            ],
            context: commandContext()
        )
        check(byCategory.first?.id == .refresh, "category order breaks equal-score ties")
    }

    static func commandPortCommandsArePerSubject() {
        let subject = commandSubject(running: true, ports: [3000, 8080])
        check(CommandCatalog.descriptor(.openPort(3000)) == nil,
              "port commands are not static catalog entries")

        func portIDs(_ descriptors: [CommandDescriptor]) -> [CommandID] {
            descriptors.compactMap { descriptor in
                if case .openPort = descriptor.id { return descriptor.id }
                return nil
            }
        }

        let palette = CommandCatalog.commands(on: .palette, subject: subject)
        let portCommands = palette.filter { descriptor in
            if case .openPort = descriptor.id { return true }
            return false
        }
        check(
            portIDs(palette) == [.openPort(3000), .openPort(8080)],
            "palette appends one command per published port in order"
        )
        check(portCommands.count == 2, "port commands are separate entries")
        let first = portCommands[0]
        check(first.title == "Open localhost:3000", "port command names the port")
        check(first.subtitle.contains("browser"), "port command explains the action")
        check(first.keywords.contains("3000") && first.keywords.contains("port"),
              "port command is searchable by port")
        check(first.category == .selection, "port command category")
        check(first.impact == .none, "port command is non-destructive")
        check(first.surfaces == [.palette, .contextMenu], "port command surfaces")
        check(first.menuRole == nil, "port command has default menu role")

        let contextMenu = CommandCatalog.commands(on: .contextMenu, subject: subject)
        check(
            portIDs(contextMenu) == [.openPort(3000), .openPort(8080)],
            "context menu includes port commands"
        )
        let menu = CommandCatalog.commands(on: .menu, subject: subject)
        check(portIDs(menu).isEmpty, "menu never includes per-row port commands")

        let runningContext = commandContext(subject: subject)
        check(first.availability(runningContext) == .available,
              "port command works while the container runs")
        let stopped = commandSubject(running: false, ports: [3000])
        check(
            first.availability(commandContext(subject: stopped))
                == .unavailable(.containerNotRunning),
            "port command requires a running container"
        )
        check(
            first.availability(commandContext()) == .unavailable(.containerNotRunning),
            "port command without a subject is unavailable"
        )

        let opened = first.action(
            CommandInvocation(id: .openPort(3000), subject: subject),
            runningContext
        )
        check(describe(opened) == "open:http://127.0.0.1:3000",
              "port command opens the matching loopback URL")
        let other = commandSubject(running: true, ports: [8080])
        let missing = first.action(
            CommandInvocation(id: .openPort(3000), subject: other),
            commandContext(subject: other)
        )
        check(describe(missing) == "none",
              "opening a port the subject no longer publishes is a no-op")
    }
}
