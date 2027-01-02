import AppKit
import SwiftUI

extension Workspace {
    func runPendingCommand() {
        guard let invocation = pendingCommand else { return }
        pendingCommand = nil
        perform(invocation)
    }

    /// `commandContext` (Loading.swift) carries only the selection count;
    /// enrich it with the running/paused split so batch availability in the
    /// palette explains a mixed selection instead of failing on run.
    var paletteCommandContext: CommandContext {
        guard resource == .containers else {
            return commandContext.withSelectionCounts(running: nil, paused: nil)
        }
        let targets = selectedContainerRows
        return commandContext.withSelectionCounts(
            running: targets.filter(\.running).count,
            paused: targets.filter(\.paused).count
        )
    }

    private func perform(_ invocation: CommandInvocation) {
        let context = paletteCommandContext.focusing(invocation.subject)
        guard let descriptor = CommandCatalog.commands(on: .palette, subject: invocation.subject)
            .first(where: { $0.id == invocation.id }),
              descriptor.availability(context).isAvailable else { return }
        apply(descriptor.action(invocation, context))
    }

    private func apply(_ intent: CommandIntent) {
        let actions = workspaceActions
        switch intent {
        case .none:
            return
        case .reload:
            actions.refresh()
        case .selectPage(let page):
            actions.select(page)
        case .setRuntime(let next):
            runtime = next
        case .toggleSidebar:
            actions.toggleSidebar()
        case .showPalette:
            showPalette = true
        case .newItem:
            actions.newItem()
        case .openRunSheet(let reference):
            prepareRun(reference)
        case .openCreateSheet(let page):
            resource = page
            name = ""
            ipv6Enabled = false
            ipv6Subnet = ""
            showCreate = true
        case .openCompose:
            actions.compose()
        case .openConsole(let item):
            console(item)
        case .openLogs(let item):
            // Pods have their own bounded log sheet; the container log
            // sheet cannot address a pod by name alone.
            if resource == .pods {
                podLogs(item)
            } else if resource == .machines {
                machineLogs = item
            } else {
                logsTarget = item
            }
        case .liveStats(let item):
            statsTarget = item
        case .openRenameSheet(let item):
            renameTarget = item
        case .openLimitsSheet(let item):
            limitsTarget = item
        case .openCommitSheet(let item):
            commitTarget = item
        case .openStopTimeoutSheet(let item):
            stopTimeoutTarget = item
        case .openKillSheet(let item):
            killTarget = item
        case .openTagSheet(let item):
            tagTarget = item
        case .openPushSheet(let item):
            pushTarget = item
        case .openNetworkAttach(let item, let connect):
            networkAttachTarget = NetworkAttachTarget(item: item, connect: connect)
        case .openRegistryLogin:
            registryLoginShown = true
        case .openRegistryLogout:
            registryLogoutShown = true
        case .copy(let value):
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(value, forType: .string)
        case .open(let url):
            NSWorkspace.shared.open(url)
        case .checkForUpdates:
            actions.checkForUpdates()
        case .storage:
            actions.storage()
        case .startRuntime:
            actions.startRuntime()
        case .resourceUsage:
            actions.statsForSelection()
        case .confirmStopRuntime:
            actions.stopRuntime()
        case .confirmRemoval(let request):
            if request.resource == .machines {
                machineDelete = request.item
            } else {
                removal = request
                confirmDelete = true
            }
        case .batchAction(let verb):
            beginBatchAction(verb)
        case .engine(let caption, let arguments):
            if resource == .machines {
                machineEngine(caption, arguments)
            } else {
                act(caption, arguments)
            }
        }
    }

    @ViewBuilder var content: some View {
        VStack(spacing: 0) {
            if resource.isKubernetes {
                K8sStatusBar(
                    item: k8sStatusItem,
                    error: k8sStatus?.error,
                    busy: busy,
                    onStart: { act("Kubernetes", ["k8s-start"]) },
                    onEnable: { act("Kubernetes", ["k8s-enable"]) },
                    onDisable: { confirmK8sDisable = true },
                    onKubeconfig: { fetchKubeconfig() }
                )
                K8sNamespaceBar(namespace: $k8sNamespace, statuses: k8sStatuses, status: $k8sStatusFilter)
                if resource == .services {
                    K8sForwardBar(
                        forwards: forwards,
                        busyPort: forwardBusy,
                        onStop: { stopForward($0) }
                    )
                }
                Divider()
            }
            pageContent
        }
    }

    @ViewBuilder private var pageContent: some View {
        if let snapshot {
            if let error = snapshot.error {
                if resource == .machines {
                    MachineErrorView(error: error, onRetry: { reload() })
                } else if runtime == .apple && startingRuntime {
                    LoadingView(resource: resource, reduceMotion: reduceMotion)
                } else {
                    RuntimeErrorView(
                        runtime: runtime,
                        error: error,
                        busy: busy,
                        reduceTransparency: reduceTransparency,
                        onRetry: { reload() },
                        onStart: { act("Start", ["boot"]) },
                        onStartKubernetes: resource.isKubernetes
                            ? { act("Kubernetes", ["k8s-start"]) }
                            : nil
                    )
                }
            } else if rows.isEmpty {
                if resource == .machines {
                    MachineEmptyState(
                        query: query,
                        onNew: { newItem() },
                        onClear: { query = "" }
                    )
                } else {
                    EmptyStateView(
                        resource: resource,
                        query: query.isEmpty ? k8sStatusFilter : query,
                        busy: busy,
                        onNew: { newItem() },
                        onClear: { query = ""; k8sStatusFilter = "" }
                    )
                }
            } else if resource == .machines {
                MachineTable(
                    rows: rows,
                    selection: $selection,
                    sortOrder: sortBinding,
                    busy: inFlight,
                    onStart: { machineAct("start", $0) },
                    onStop: { machineAct("stop", $0) },
                    onClone: { machineCloneTarget = $0 },
                    onExport: { exportMachine($0) },
                    onSnapshots: { machineSnapshotsTarget = $0 },
                    onResources: { machineResourcesTarget = $0 },
                    onPassthrough: { machinePassthroughTarget = MachinePassthroughTarget(item: $0) },
                    onDelete: { machineDelete = $0 },
                    onSSHConfig: { copySSHConfig($0) },
                    onLogs: { machineLogs = $0 },
                    onPrimary: { machineLogs = $0.item }
                )
            } else {
                VStack(spacing: 0) {
                    if resource == .containers, let composeFilter {
                        HStack(spacing: 8) {
                            Label("Compose project: \(composeFilter)", systemImage: "square.stack.3d.up")
                                .font(.callout)
                                .accessibilityLabel("Filtering containers for Compose project \(composeFilter)")
                            Spacer()
                            Button("Show All Containers") {
                                self.composeFilter = nil
                                applyFilter()
                            }
                            .accessibilityHint("Clears the Compose project filter")
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(.quaternary)
                        Divider()
                    }
                    ResourceTable(
                        rows: rows,
                        resource: resource,
                        selection: $selectedRows,
                        sortOrder: sortBinding,
                        differentiateWithoutColor: differentiateWithoutColor,
                        onDelete: { deleteSelected() },
                        onRunImage: { row in prepareRun(runtime == .apple ? row.name : row.item.key) },
                        onPrimary: { row in
                            if resource == .pods { podLogs(row.item); return }
                            guard resource == .containers else { return }
                            if row.running { console(row.item) }
                            else { logsTarget = row.item }
                        },
                        rowMenu: { row in rowActions(row) },
                        contextMenu: { row in contextActions(row) }
                    )
                }
            }
        } else {
            LoadingView(resource: resource, reduceMotion: reduceMotion)
        }
    }

    @ViewBuilder private func rowActions(_ row: Row) -> some View {
        if resource == .services {
            serviceActions(row)
        } else if resource == .networks {
            networkActions(row)
        } else if resource == .images {
            imageActions(row)
        } else if resource == .volumes {
            volumeActions(row)
        } else {
            containerActions(row)
        }
    }

    @ViewBuilder private func containerActions(_ row: Row) -> some View {
        let item = row.item
        let running = row.running
        if row.paused {
            Button("Unpause") { act(item.name, ["unpause", item.key]) }
        } else {
            Button(running ? "Stop" : "Start") { act(item.name, [running ? "stop" : "start", item.key]) }
        }
        if running {
            ForEach(row.portLinks) { link in
                Link("Open localhost:\(link.port)", destination: link.url)
            }
            Button("Restart") { act(item.name, ["restart", item.key]) }
            Button("Stop with Timeout…") { stopTimeoutTarget = item }
            Button("Kill…") { killTarget = item }
            Button("Run shell command…") { console(item) }
            if runtime == .docker {
                Button("Debug shell…") { debugShellTarget = item }
            }
            Button("Live resource usage…") { statsTarget = item }
            if runtime == .docker {
                Button("Pause") { act(item.name, ["pause", item.key]) }
            }
        }
        Button("Export Filesystem…") { exportContainerFilesystem(row) }
        if resource == .containers,
           domainsProxy.domainNames.contains(item.name.lowercased()) {
            if case .running(let port) = domainsProxy.status,
               let url = URL(string: "http://\(item.name.lowercased()).kiln.local:\(port)") {
                Link("Open HTTP Domain", destination: url)
            }
            if case .running = domainsProxy.httpsStatus,
               let url = URL(string: "https://\(item.name.lowercased()).kiln.local:\(DomainsProxy.httpsPort)") {
                Link("Open HTTPS Domain", destination: url)
            }
        }
        Divider()
        Button("Logs") { logsTarget = item }
        Button("Inspect") { act("Inspect", ["inspect-resource", "container", item.key]) }
        if runtime == .docker {
            Button("Rename…") { renameTarget = item }
            Button("Resource Limits…") { limitsTarget = item }
            Button("Manage Checkpoints…") { checkpointTarget = item }
        }
        Button("Commit to Image…") { commitTarget = item }
        Button("Copy ID") {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(item.key, forType: .string)
        }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: resource)
            confirmDelete = true
        }
    }

    @ViewBuilder private func contextActions(_ row: Row) -> some View {
        if resource == .containers {
            rowActions(row)
        } else if resource == .pods {
            Button("Logs…") { podLogs(row.item) }
            Button("Copy Pod Name") { copy(row.item.name) }
            if let namespace = row.item.k8s?.namespace {
                Button("Copy Namespace") { copy(namespace) }
            }
        } else if resource == .services {
            serviceActions(row)
        } else if !resource.isKubernetes {
            if resource == .images {
                imageActions(row)
            } else if resource == .networks {
                networkActions(row)
            } else if resource == .volumes {
                volumeActions(row)
            } else {
                Button("Remove…", role: .destructive) {
                    removal = RemovalRequest(item: row.item, resource: resource)
                    confirmDelete = true
                }
            }
        }
    }

    @ViewBuilder private func imageActions(_ row: Row) -> some View {
        let item = row.item
        Button("Run") { prepareRun(runtime == .apple ? row.name : row.item.key) }
        Button("Tag Image…") { tagTarget = item }
        Button("Push Image…") { pushTarget = item }
        Button("Save Image…") { saveImage(row) }
        Divider()
        Button("Inspect") { act("Inspect", ["inspect-resource", "image", item.key]) }
        Button("Copy ID") { copy(item.key) }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: .images)
            confirmDelete = true
        }
    }

    @ViewBuilder private func volumeActions(_ row: Row) -> some View {
        let item = row.item
        // Volume archives are a Docker-VM feature: Apple volumes are ext4
        // images on the Mac, not directories the engine can tar.
        if runtime == .docker {
            Button("Export Volume…") { exportVolume(row) }
            Button("Import into Volume…") { importVolume(row) }
            Divider()
        }
        Button("Inspect") { act("Inspect", ["inspect-resource", "volume", item.key]) }
        Button("Copy ID") { copy(item.key) }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: .volumes)
            confirmDelete = true
        }
    }

    @ViewBuilder private func networkActions(_ row: Row) -> some View {
        let item = row.item
        if runtime == .docker {
            Button("Connect Container…") {
                networkAttachTarget = NetworkAttachTarget(item: item, connect: true)
            }
            Button("Disconnect Container…") {
                networkAttachTarget = NetworkAttachTarget(item: item, connect: false)
            }
            Divider()
        }
        Button("Copy ID") { copy(item.key) }
        Button("Inspect") { act("Inspect", ["inspect-resource", "network", item.key]) }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: .networks)
            confirmDelete = true
        }
    }

    /// The namespace a row belongs to, from the engine metadata when present
    /// and otherwise from `<context>/<namespace>/<kind>/<name>`.
}
