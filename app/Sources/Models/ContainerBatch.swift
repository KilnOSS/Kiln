import Foundation

enum ContainerBatchAction {
    static func problem(
        _ verb: String,
        selectedCount: Int,
        runningCount: Int
    ) -> String? {
        guard selectedCount > 1 else { return "Select at least two containers." }
        guard runningCount >= 0, runningCount <= selectedCount else {
            return "The selected container states are inconsistent."
        }
        switch verb {
        case "start":
            return runningCount == 0
                ? nil : "Select only stopped containers to start them as a batch."
        case "stop", "restart":
            return runningCount == selectedCount
                ? nil : "Select only running containers to \(verb) them as a batch."
        case "delete":
            return nil
        default:
            return "Unsupported batch action."
        }
    }
}
