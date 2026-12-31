import Foundation

struct OpenPort: Identifiable, Equatable, Sendable {
    let processID: Int32
    let processName: String
    let protocolName: String
    let address: String
    let port: UInt16

    var id: String {
        "\(processID):\(protocolName):\(address):\(port)"
    }

    var endpoint: String {
        let host = address.contains(":") ? "[\(address)]" : address
        return "\(host):\(port)"
    }
}

enum OpenPortScanner {
    private static let lsof = URL(fileURLWithPath: "/usr/sbin/lsof")

    static func scan() throws -> [OpenPort] {
        let tcp = try run(arguments: ["-iTCP", "-sTCP:LISTEN"])
        let udp = try run(arguments: ["-iUDP"])
        return parse(tcp + "\n" + udp)
    }

    static func parse(_ output: String) -> [OpenPort] {
        var processID: Int32?
        var processName = ""
        var protocolName = ""
        var ports: [OpenPort] = []
        var seen = Set<String>()

        for field in output.split(whereSeparator: \.isNewline) {
            guard let key = field.first else { continue }
            let value = String(field.dropFirst())
            switch key {
            case "p":
                processID = Int32(value)
                processName = ""
                protocolName = ""
            case "c":
                processName = value
            case "P":
                protocolName = value
            case "n":
                guard let processID,
                      protocolName == "TCP" || protocolName == "UDP",
                      let endpoint = parseEndpoint(value),
                      !processName.isEmpty else { continue }
                let port = OpenPort(
                    processID: processID,
                    processName: processName,
                    protocolName: protocolName,
                    address: endpoint.address,
                    port: endpoint.port
                )
                if seen.insert(port.id).inserted {
                    ports.append(port)
                }
            default:
                continue
            }
        }

        return ports.sorted {
            if $0.port != $1.port { return $0.port < $1.port }
            if $0.protocolName != $1.protocolName {
                return $0.protocolName < $1.protocolName
            }
            if $0.address != $1.address { return $0.address < $1.address }
            return $0.processName < $1.processName
        }
    }

    private static func run(arguments: [String]) throws -> String {
        let process = Process()
        let pipe = Pipe()
        process.executableURL = lsof
        process.arguments = ["-nP"] + arguments + ["-FpcnP"]
        process.standardOutput = pipe
        process.standardError = pipe
        try process.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        let output = String(decoding: data, as: UTF8.self)
        if process.terminationStatus == 1, output.isEmpty {
            return ""
        }
        guard process.terminationStatus == 0 else {
            throw ScannerError.commandFailed(output.trimmingCharacters(in: .whitespacesAndNewlines))
        }
        return output
    }

    private static func parseEndpoint(_ value: String) -> (address: String, port: UInt16)? {
        // UDP sockets can be connected; lsof prints local->remote. The port
        // inventory must report the local bind, not the remote peer.
        let localEndpoint = value.split(separator: "->", maxSplits: 1).first.map(String.init) ?? value
        guard let separator = localEndpoint.lastIndex(of: ":") else { return nil }
        let rawAddress = String(localEndpoint[..<separator])
        let rawPort = localEndpoint[localEndpoint.index(after: separator)...]
        guard let port = UInt16(rawPort), port > 0 else { return nil }
        let address: String
        if rawAddress.hasPrefix("["), rawAddress.hasSuffix("]") {
            address = String(rawAddress.dropFirst().dropLast())
        } else {
            address = rawAddress
        }
        guard !address.isEmpty else { return nil }
        return (address, port)
    }

    enum ScannerError: LocalizedError {
        case commandFailed(String)

        var errorDescription: String? {
            switch self {
            case .commandFailed(let output):
                output.isEmpty ? "Could not read listening ports with lsof." : output
            }
        }
    }
}
