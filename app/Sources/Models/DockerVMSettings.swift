import Foundation

struct DockerVMSettings: Equatable {
    var cpus: Int
    var memoryMiB: Int

    static let defaults = DockerVMSettings(cpus: 2, memoryMiB: 2048)

    static func decode(from data: Data?, fallback: DockerVMSettings = .defaults) -> DockerVMSettings? {
        guard let data,
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return nil
        }
        let cpus = object["cpus"] as? Int ?? object["vcpus"] as? Int ?? fallback.cpus
        let memory = object["memoryMiB"] as? Int ?? object["memory"] as? Int ?? fallback.memoryMiB
        return DockerVMSettings(
            cpus: min(max(cpus, 1), 8),
            memoryMiB: min(max(memory, 1024), 8192)
        )
    }

    func encoded(preserving data: Data?) throws -> Data {
        var object: [String: Any] = [:]
        if let data,
           let existing = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
            object = existing
        }
        object["cpus"] = cpus
        object["memoryMiB"] = memoryMiB
        return try JSONSerialization.data(
            withJSONObject: object,
            options: [.prettyPrinted, .sortedKeys]
        )
    }
}
