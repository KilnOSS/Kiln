import Foundation

struct CheckpointControls: Equatable {
    let canCreate: Bool
    let canRestore: Bool

    init(isRunning: Bool, isBusy: Bool, checkpointName: String) {
        let hasName = !checkpointName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        canCreate = !isBusy && isRunning && hasName
        canRestore = !isBusy && !isRunning && hasName
    }
}
