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
        print("Feature model tests passed")
    }

    static func check(_ condition: Bool, _ message: String,
                      line: UInt = #line) {
        precondition(condition, "line \(line): \(message)")
    }

    static func settingsDecodeAndClamp() throws {
        let legacy = Data(#"{"vcpus":99,"memory":512,"shareRw":"/repo"}"#.utf8)
        let loaded = DockerVMSettings.decode(from: legacy)
        check(loaded == DockerVMSettings(cpus: 8, memoryMiB: 1024),
              "legacy aliases clamp to the UI-supported range")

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
        let encoded = try DockerVMSettings(cpus: 6, memoryMiB: 4096).encoded(preserving: existing)
        let object = try JSONSerialization.jsonObject(with: encoded) as? [String: Any]
        check(object?["cpus"] as? Int == 6, "saved CPU count")
        check(object?["memoryMiB"] as? Int == 4096, "saved memory")
        check(object?["shareRw"] as? String == "/workspace",
              "read-write share configuration survives resource edits")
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
    }
}
