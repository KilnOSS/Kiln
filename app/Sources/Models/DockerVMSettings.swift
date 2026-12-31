import Foundation

struct DockerVMSettings: Equatable {
    static let maxShareRoots = 16

    var cpus: Int
    var memoryMiB: Int
    var shareRoot: String? = nil
    var additionalShareRoots: [String] = []

    var shareRoots: [String] {
        [shareRoot].compactMap { $0 } + additionalShareRoots
    }

    static let defaults = DockerVMSettings(cpus: 2, memoryMiB: 2048)

    static func decode(from data: Data?, fallback: DockerVMSettings = .defaults) -> DockerVMSettings? {
        guard let data,
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return nil
        }
        let cpus = object["cpus"] as? Int ?? object["vcpus"] as? Int ?? fallback.cpus
        let memory = object["memoryMiB"] as? Int ?? object["memory"] as? Int ?? fallback.memoryMiB
        var shareRoot = object.keys.contains("shareRw")
            ? object["shareRw"] as? String
            : fallback.shareRoot
        var additionalShareRoots = object.keys.contains("shareRws")
            ? object["shareRws"] as? [String] ?? []
            : fallback.additionalShareRoots
        if !object.keys.contains("shareRw"), object.keys.contains("shareRws"),
           let first = additionalShareRoots.first {
            shareRoot = first
            additionalShareRoots.removeFirst()
        }
        return DockerVMSettings(
            cpus: min(max(cpus, 1), 8),
            memoryMiB: min(max(memory, 1024), 8192),
            shareRoot: shareRoot,
            additionalShareRoots: additionalShareRoots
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
        object["shareRw"] = shareRoot.map { $0 as Any } ?? NSNull()
        object["shareRws"] = additionalShareRoots
        return try JSONSerialization.data(
            withJSONObject: object,
            options: [.prettyPrinted, .sortedKeys]
        )
    }
}
