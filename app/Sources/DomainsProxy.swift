import Combine
import Foundation
import Network

/// Loopback HTTP/1.1 proxy for `<container>.kiln.local` host names.
///
/// Phase 1: no DNS changes, no administrator rights and no privileged port.
/// It listens on 127.0.0.1 only and routes a request to the host port that the
/// matching container already published, taken from the current inventory
/// snapshot. The request never chooses its own upstream.
@MainActor
final class DomainsProxy: ObservableObject {
    enum Status: Equatable {
        case stopped
        case starting
        case running(port: UInt16)
        case failed(String)

        var text: String {
            switch self {
            case .stopped: "Stopped"
            case .starting: "Starting…"
            case .running(let port): "Running on 127.0.0.1:\(port)"
            case .failed(let message): "Failed: \(message)"
            }
        }
    }

    static let shared = DomainsProxy()
    nonisolated static let defaultPort: UInt16 = 18080

    @Published private(set) var status: Status = .stopped

    private var server: ProxyServer?
    private var containers: [Item] = []

    private init() {}

    /// Replaces the routing snapshot. Called when the proxy starts and again
    /// whenever the container inventory changes; there is no polling.
    func update(containers: [Item]) {
        self.containers = containers
        server?.updateHosts(Self.hostMap(containers))
    }

    func start(port: UInt16 = DomainsProxy.defaultPort) {
        guard server == nil else { return }
        status = .starting
        let server = ProxyServer(port: port, hosts: Self.hostMap(containers)) { [weak self] event in
            Task { @MainActor in self?.handle(event) }
        }
        do {
            try server.start()
            self.server = server
        } catch {
            status = .failed(error.localizedDescription)
        }
    }

    func stop() {
        server?.stop()
        server = nil
        status = .stopped
    }

    private func handle(_ event: ProxyServer.Event) {
        guard server != nil else { return }
        switch event {
        case .ready(let port):
            status = .running(port: port)
        case .failed(let message):
            status = .failed(message)
            server?.stop()
            server = nil
        }
    }

    /// Container display name to its published loopback host ports. Only
    /// running containers with at least one published port can be a target.
    nonisolated static func hostMap(_ containers: [Item]) -> [String: [UInt16]] {
        var map: [String: [UInt16]] = [:]
        for item in containers {
            guard item.state.caseInsensitiveCompare("running") == .orderedSame else { continue }
            let ports = (item.localPorts ?? []).filter { $0 > 0 }
            guard !ports.isEmpty else { continue }
            map[item.name] = ports
        }
        return map
    }
}

/// Networking half of the proxy. All mutable state is confined to one serial
/// queue, which is why it can be marked `@unchecked Sendable` while the UI
/// wrapper stays on the main actor.
final class ProxyServer: @unchecked Sendable {
    enum Event: Sendable {
        case ready(UInt16)
        case failed(String)
    }

    enum ProxyError: LocalizedError {
        case invalidPort

        var errorDescription: String? { "The proxy port is invalid." }
    }

    private final class Bridge {
        let client: NWConnection
        var upstream: NWConnection?
        var head = Data()
        var routed = false
        var upstreamReady = false
        var finished = false
        var closed = false

        init(client: NWConnection) {
            self.client = client
        }
    }

    private struct RequestHead {
        let method: String
        let target: String
        let host: String?
    }

    private static let maxConnections = 32
    private static let headLimit = 32 * 1024
    private static let headerLimit = 100
    private static let chunk = 16 * 1024
    private static let headTimeout: DispatchTimeInterval = .seconds(15)
    private static let connectTimeout: DispatchTimeInterval = .seconds(5)
    private static let separator = Data("\r\n\r\n".utf8)

    private let queue = DispatchQueue(label: "com.kiln.domains-proxy")
    private let port: UInt16
    private let onEvent: @Sendable (Event) -> Void
    private var listener: NWListener?
    private var hosts: [String: [UInt16]]
    private var bridges: [ObjectIdentifier: Bridge] = [:]

    init(port: UInt16, hosts: [String: [UInt16]],
         onEvent: @escaping @Sendable (Event) -> Void) {
        self.port = port
        self.hosts = hosts
        self.onEvent = onEvent
    }

    func updateHosts(_ hosts: [String: [UInt16]]) {
        queue.async { self.hosts = hosts }
    }

    func start() throws {
        guard let nwPort = NWEndpoint.Port(rawValue: port) else {
            throw ProxyError.invalidPort
        }
        // A fresh parameters object, not the shared `NWParameters.tcp`
        // default: setting the local endpoint must not leak into outgoing
        // connections.
        let parameters = NWParameters(tls: nil, tcp: NWProtocolTCP.Options())
        parameters.allowLocalEndpointReuse = true
        // Bind the loopback address itself. Without this the listener would
        // accept connections from every interface.
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: nwPort)
        let listener = try NWListener(using: parameters)
        self.listener = listener

        listener.stateUpdateHandler = { [weak self] state in
            guard let self else { return }
            switch state {
            case .ready:
                self.onEvent(.ready(self.listener?.port?.rawValue ?? self.port))
            case .failed(let error):
                self.onEvent(.failed(error.localizedDescription))
            default:
                break
            }
        }
        listener.newConnectionHandler = { [weak self] connection in
            self?.accept(connection)
        }
        listener.start(queue: queue)
    }

    func stop() {
        queue.async {
            self.listener?.cancel()
            self.listener = nil
            let open = Array(self.bridges.values)
            for bridge in open { self.close(bridge) }
            self.bridges.removeAll()
        }
    }

    // MARK: - Accepting

    private func accept(_ connection: NWConnection) {
        let bridge = Bridge(client: connection)
        bridges[ObjectIdentifier(connection)] = bridge
        connection.stateUpdateHandler = { [weak self, weak bridge] state in
            guard let self, let bridge else { return }
            switch state {
            case .failed, .cancelled:
                self.close(bridge)
            default:
                break
            }
        }
        connection.start(queue: queue)

        guard bridges.count <= Self.maxConnections else {
            respond(bridge, status: 503, reason: "Service Unavailable",
                    body: "Too many proxy connections. Try again shortly.")
            return
        }
        scheduleHeadTimeout(bridge)
        readHead(bridge)
    }

    private func scheduleHeadTimeout(_ bridge: Bridge) {
        queue.asyncAfter(deadline: .now() + Self.headTimeout) { [weak self, weak bridge] in
            guard let self, let bridge, !bridge.closed, !bridge.finished,
                  !bridge.routed else { return }
            self.respond(bridge, status: 408, reason: "Request Timeout",
                         body: "The request head timed out.")
        }
    }

    // MARK: - Reading the head

    private func readHead(_ bridge: Bridge) {
        guard !bridge.closed, !bridge.finished else { return }
        bridge.client.receive(minimumIncompleteLength: 1, maximumLength: Self.chunk) {
            [weak self, weak bridge] data, _, isComplete, error in
            guard let self, let bridge, !bridge.closed, !bridge.finished else { return }
            if let data { bridge.head.append(data) }
            if bridge.head.count > Self.headLimit {
                self.respond(bridge, status: 431, reason: "Request Header Fields Too Large",
                             body: "The request head is too large.")
                return
            }
            if let range = bridge.head.range(of: Self.separator) {
                let head = Data(bridge.head[..<range.upperBound])
                let rest = Data(bridge.head[range.upperBound...])
                self.route(bridge, head: head, rest: rest)
                return
            }
            if isComplete || error != nil {
                self.respond(bridge, status: 400, reason: "Bad Request",
                             body: "Incomplete request.")
                return
            }
            self.readHead(bridge)
        }
    }

    private static func parseHead(_ data: Data) -> RequestHead? {
        guard let text = String(data: data, encoding: .utf8) else { return nil }
        let lines = text.components(separatedBy: "\r\n")
        guard let requestLine = lines.first else { return nil }
        let parts = requestLine.split(separator: " ", omittingEmptySubsequences: false)
        guard parts.count == 3 else { return nil }
        let method = String(parts[0])
        let target = String(parts[1])
        let version = String(parts[2])
        guard !method.isEmpty,
              method.allSatisfy({ $0.isUppercase || $0 == "-" }),
              version == "HTTP/1.1" || version == "HTTP/1.0",
              target.hasPrefix("/"), method != "CONNECT"
        else { return nil }

        var host: String?
        var count = 0
        for line in lines.dropFirst() {
            if line.isEmpty { continue }
            // Obsolete line folding is rejected rather than unfolded.
            if line.hasPrefix(" ") || line.hasPrefix("\t") { return nil }
            guard let colon = line.firstIndex(of: ":") else { return nil }
            let name = line[..<colon]
            guard !name.isEmpty, name.allSatisfy({ !$0.isWhitespace }) else { return nil }
            count += 1
            guard count <= headerLimit else { return nil }
            let value = line[line.index(after: colon)...]
                .trimmingCharacters(in: .whitespaces)
            if name.caseInsensitiveCompare("Host") == .orderedSame {
                // More than one Host is ambiguous and must not be routed.
                if host != nil { return nil }
                host = value
            }
        }
        return RequestHead(method: method, target: target, host: host)
    }

    // MARK: - Routing

    private func route(_ bridge: Bridge, head: Data, rest: Data) {
        bridge.routed = true
        guard let request = Self.parseHead(head) else {
            respond(bridge, status: 400, reason: "Bad Request",
                    body: "Malformed HTTP request.")
            return
        }
        guard let hostValue = request.host else {
            respond(bridge, status: 400, reason: "Bad Request",
                    body: "The request has no Host header.")
            return
        }
        guard let host = DomainHost.parse(hostValue) else {
            respond(bridge, status: 400, reason: "Bad Request",
                    body: "The Host header is not a valid Kiln domain.")
            return
        }
        guard let ports = hosts[host.label], let first = ports.first else {
            respond(bridge, status: 404, reason: "Not Found",
                    body: "No running container is published as \(host.label).kiln.local.")
            return
        }
        // A client-supplied port is honored only when the container already
        // publishes it; otherwise the first published port is used. The
        // request can never select an arbitrary upstream port.
        let port = host.port.flatMap { ports.contains($0) ? $0 : nil } ?? first
        connect(bridge, head: head, rest: rest, port: port)
    }

    private func connect(_ bridge: Bridge, head: Data, rest: Data, port: UInt16) {
        guard let nwPort = NWEndpoint.Port(rawValue: port) else {
            respond(bridge, status: 502, reason: "Bad Gateway",
                    body: "The container has no usable published port.")
            return
        }
        let upstream = NWConnection(host: "127.0.0.1", port: nwPort, using: .tcp)
        bridge.upstream = upstream
        // The head was consumed from the client, so replay it (plus anything
        // already read past it) before switching to raw piping.
        var initial = head
        initial.append(rest)
        upstream.stateUpdateHandler = { [weak self, weak bridge] state in
            guard let self, let bridge, !bridge.closed else { return }
            switch state {
            case .ready:
                guard !bridge.upstreamReady else { return }
                bridge.upstreamReady = true
                upstream.send(content: initial, completion: .contentProcessed { [weak self] error in
                    guard let self else { return }
                    if error != nil { self.close(bridge) } else { self.pipe(bridge) }
                })
            case .failed:
                if bridge.upstreamReady {
                    self.close(bridge)
                } else {
                    bridge.upstreamReady = true
                    self.respond(bridge, status: 502, reason: "Bad Gateway",
                                 body: "The container is not reachable.")
                }
            case .waiting:
                guard !bridge.upstreamReady else { return }
                bridge.upstreamReady = true
                self.respond(bridge, status: 502, reason: "Bad Gateway",
                             body: "The container is not reachable.")
            case .cancelled:
                self.close(bridge)
            default:
                break
            }
        }
        upstream.start(queue: queue)

        queue.asyncAfter(deadline: .now() + Self.connectTimeout) { [weak self, weak bridge] in
            guard let self, let bridge, !bridge.closed, !bridge.upstreamReady else { return }
            bridge.upstreamReady = true
            self.respond(bridge, status: 504, reason: "Gateway Timeout",
                         body: "The container did not accept the connection.")
        }
    }

    // MARK: - Piping

    private func pipe(_ bridge: Bridge) {
        guard let upstream = bridge.upstream, !bridge.closed else { return }
        pump(from: bridge.client, to: upstream, bridge: bridge)
        pump(from: upstream, to: bridge.client, bridge: bridge)
    }

    /// One outstanding receive per direction: the next read is issued only
    /// after the previous chunk was handed to the other side, so a slow reader
    /// applies backpressure instead of growing a buffer.
    private func pump(from source: NWConnection, to destination: NWConnection, bridge: Bridge) {
        guard !bridge.closed else { return }
        source.receive(minimumIncompleteLength: 1, maximumLength: Self.chunk) {
            [weak self, weak bridge] data, _, isComplete, error in
            guard let self, let bridge, !bridge.closed else { return }
            if let data, !data.isEmpty {
                destination.send(content: data, completion: .contentProcessed { [weak self] sendError in
                    guard let self else { return }
                    if sendError != nil || isComplete || error != nil {
                        self.close(bridge)
                    } else {
                        self.pump(from: source, to: destination, bridge: bridge)
                    }
                })
            } else if isComplete || error != nil {
                self.close(bridge)
            } else {
                self.pump(from: source, to: destination, bridge: bridge)
            }
        }
    }

    // MARK: - Responding and teardown

    private func respond(_ bridge: Bridge, status: Int, reason: String, body: String) {
        guard !bridge.closed, !bridge.finished else { return }
        bridge.finished = true
        bridge.upstream?.stateUpdateHandler = nil
        bridge.upstream?.cancel()
        bridge.upstream = nil
        let payload = Data(body.utf8)
        let head = "HTTP/1.1 \(status) \(reason)\r\n"
            + "Content-Type: text/plain; charset=utf-8\r\n"
            + "Content-Length: \(payload.count)\r\n"
            + "Connection: close\r\n\r\n"
        var response = Data(head.utf8)
        response.append(payload)
        bridge.client.send(content: response, completion: .contentProcessed { [weak self] _ in
            guard let self else { return }
            self.close(bridge)
        })
    }

    private func close(_ bridge: Bridge) {
        guard !bridge.closed else { return }
        bridge.closed = true
        bridge.client.stateUpdateHandler = nil
        bridge.client.cancel()
        bridge.upstream?.stateUpdateHandler = nil
        bridge.upstream?.cancel()
        bridge.upstream = nil
        bridges[ObjectIdentifier(bridge.client)] = nil
    }
}
