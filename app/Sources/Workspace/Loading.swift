import AppKit
import SwiftUI

extension Workspace {
    func prepareRuntime() async {
        // A task superseded before it first runs must not write the flags
        // its successor owns.
        if Task.isCancelled { return }
        let provider = runtime
        startingRuntime = provider == .apple
        awaitingBootReload = false
        await loadCapabilities()
        guard !Task.isCancelled, provider == .apple, runtime == .apple else {
            if !Task.isCancelled { startingRuntime = false }
            return
        }
        await startAppleRuntimeIfNeeded()
    }

    /// Apple's apiserver can take tens of seconds to start, especially on the
    /// first launch after boot. Start it automatically instead of stopping at
    /// the "Start runtime" prompt; failures still fall through to the normal
    /// error view with Retry and Start runtime.
    private func startAppleRuntimeIfNeeded() async {
        startingRuntime = true
        let reply = await Reply.request(.apple, ["boot"], timeout: Reply.actionTimeout)
        guard !Task.isCancelled, runtime == .apple else {
            // The successor task owns these flags; a superseded boot must
            // not clear the starting state it just set.
            if !Task.isCancelled {
                startingRuntime = false
                awaitingBootReload = false
            }
            return
        }
        if reply.error == nil {
            awaitingBootReload = true
        } else {
            startingRuntime = false
        }
        inventory.invalidate(.apple)
        refresh = UUID()
    }

    private func loadCapabilities() async {
        let provider = runtime
        let reply = await Reply.request(provider, ["capabilities"])
        guard !Task.isCancelled, runtime == provider,
              reply.error == nil, let reported = reply.capabilities else { return }
        capabilities = reported
    }

    func loadSection() async {
        let provider = runtime, section = resource
        let namespaceArgs = k8sNamespace.isEmpty
            ? ["--all-namespaces"] : ["--namespace", k8sNamespace]
        let scope = section.isKubernetes ? k8sNamespace : ""
        // Machines come from one shared backend, so they are keyed under one
        // runtime: switching the picker must not cache the listing twice.
        let cacheRuntime: Runtime = section == .machines ? .apple : provider
        let reply = await inventory.load(cacheRuntime, section, scope: scope) {
            if section == .machines {
                // Machines dispatch under their own provider token; the
                // runtime picker only decides which cached copy is shown.
                return await Reply.request(provider: "machine", ["list"])
            }
            if section.isKubernetes {
                return await Reply.request(provider, [section.rawValue] + namespaceArgs)
            }
            return await Reply.request(provider, [section.rawValue])
        }
        // Identity, not just cancellation: the captured provider, section
        // and scope must still be on screen, and an abandoned flight's
        // "Cancelled." must not replace the snapshot already showing (or
        // clear the boot-reload flags below before its successor arrives).
        guard !Task.isCancelled, runtime == provider, resource == section,
              !section.isKubernetes || k8sNamespace == scope,
              reply.error != Reply.cancelledMessage else { return }
        snapshot = reply
        if awaitingBootReload {
            awaitingBootReload = false
            startingRuntime = false
        }
        if section == .containers, let items = reply.items {
            DomainsProxy.shared.update(containers: items)
        }
        reconcilePending()
        rebuildRows()
        // The status strip is read-only and shares the same 20 s cache. It is
        // fetched after the table so the page renders immediately.
        if section.isKubernetes, provider == .docker {
            await loadK8sStatus(provider)
        }
    }

    private func loadK8sStatus(_ provider: Runtime) async {
        let reply = await inventory.load(provider, .pods, scope: "k8s-status") {
            await Reply.request(provider, ["k8s-status"])
        }
        guard !Task.isCancelled, runtime == provider, resource.isKubernetes,
              reply.error != Reply.cancelledMessage else { return }
        k8sStatus = reply
    }

    var k8sStatusItem: Item? {
        k8sStatus?.items?.first { $0.k8s?.kind == "status" }
    }

    /// The one closure bag still injected through `FocusedValues`, so the menu,
    /// toolbar and palette share the same actions instead of duplicating them.
    var workspaceActions: WorkspaceActions {
        WorkspaceActions(
            refresh: { reload() },
            newItem: { newItem() },
            checkForUpdates: { checkForUpdates() },
            checkingForUpdates: checkingForUpdates,
            stopRuntime: { confirmStop = true },
            storage: { showStorage = true },
            startRuntime: { act("Start", ["boot"]) },
            select: { page in resource = page },
            toggleSidebar: { sidebarVisible.toggle() },
            deleteSelection: { deleteSelected() },
            statsForSelection: {
                if resource == .containers,
                   let item = commandSelectedRow?.item { statsTarget = item }
            },
            compose: { pickCompose() },
            registryLogin: {
                guard !busy, !commandContext.blockingSheetPresented else { return }
                registryLoginShown = true
            },
            registryLogout: {
                guard !busy, !commandContext.blockingSheetPresented else { return }
                registryLogoutShown = true
            },
            openPalette: { showPalette = true },
            selectedItem: commandSelectedRow?.item,
            selectedContainer: resource == .containers ? commandSelectedRow?.item : nil,
            sidebarVisible: sidebarVisible,
            runtime: runtime,
            runtimeRunning: ProviderStatus(runtime: runtime, reply: snapshot) == .connected,
            startingRuntime: startingRuntime
        )
    }

    private var commandSubject: CommandSubject? {
        commandSelectedRow.map { CommandSubject(row: $0, resource: resource) }
    }

    var selectedContainerRows: [Row] {
        rows.filter { selectedRows.contains($0.id) }
    }

    var commandSelectedRow: Row? {
        if resource == .machines {
            return rows.first(where: { $0.id == selection })
        }
        return rows.first(where: { selectedRows.contains($0.id) })
    }

    var commandContext: CommandContext {
        CommandContext(
            runtime: runtime,
            page: resource,
            busy: busy,
            checkingForUpdates: checkingForUpdates,
            hasSnapshot: snapshot?.items != nil,
            sidebarVisible: sidebarVisible,
            subject: commandSubject,
            selectedContainerCount: resource == .containers ? selectedContainerRows.count : 0,
            blockingSheetPresented: showResult || showRun || showQuickDatabase || showCreate
                || showCompose || showDevContainer || showUpdate || showStorage || showMachineCreate
                || machineLogs != nil || machineCloneTarget != nil || machineDelete != nil
                || machineImportTarget != nil || machinePassthroughTarget != nil
                || containerImportTarget != nil
                || renameTarget != nil || limitsTarget != nil || commitTarget != nil
                || stopTimeoutTarget != nil || killTarget != nil
                || tagTarget != nil || pushTarget != nil
                || networkAttachTarget != nil
                || registryLoginShown || registryLogoutShown
                || statsTarget != nil || logsTarget != nil || shellTarget != nil || debugShellTarget != nil
                || guestShellShown
                || logTarget != nil || kubeconfig != nil || forwardRequest != nil,
            paletteVisible: showPalette,
            capabilities: capabilities
        )
    }

    /// Every palette activation is applied after the sheet dismisses, so a
    /// command that opens another sheet or a confirmation dialog is not lost.
}
