import Foundation

struct ContainerDashboardStats: Decodable, Equatable, Sendable {
    let cpu: String?
    let memory: String?
    let networkRx: String?
    let networkTx: String?
    let processes: String?
    let summary: String?
    let health: String?
    let restartCount: UInt64?

    static func parse(_ output: String) -> ContainerDashboardStats? {
        guard let data = output.data(using: .utf8) else { return nil }
        return try? JSONDecoder().decode(Self.self, from: data)
    }
}

struct ContainerRuntimeDetails: Equatable, Sendable {
    let health: String?
    let restartCount: UInt64?

    init(health: String? = nil, restartCount: UInt64? = nil) {
        self.health = health
        self.restartCount = restartCount
    }

    static func parse(_ output: String) -> ContainerRuntimeDetails {
        guard
            let data = output.data(using: .utf8),
            let json = try? JSONSerialization.jsonObject(with: data)
        else {
            return ContainerRuntimeDetails()
        }

        let object = (json as? [[String: Any]])?.first ?? (json as? [String: Any])
        guard let object else { return ContainerRuntimeDetails() }

        let health = value(
            in: object,
            paths: [
                ["State", "Health", "Status"],
                ["state", "health", "status"],
                ["status", "health", "status"],
                ["health", "status"],
            ]
        ) as? String
        let restartValue = value(
            in: object,
            paths: [
                ["RestartCount"],
                ["restartCount"],
                ["status", "restartCount"],
            ]
        )
        let restartCount = (restartValue as? UInt64)
            ?? (restartValue as? String).flatMap(UInt64.init)

        return ContainerRuntimeDetails(health: health, restartCount: restartCount)
    }

    private static func value(in object: [String: Any], paths: [[String]]) -> Any? {
        for path in paths {
            var current: Any = object
            var found = true
            for component in path {
                guard
                    let dictionary = current as? [String: Any],
                    let next = dictionary[component]
                else {
                    found = false
                    break
                }
                current = next
            }
            if found, !(current is NSNull) { return current }
        }
        return nil
    }
}
