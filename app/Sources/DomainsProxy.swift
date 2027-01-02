import Combine
import Darwin
import Foundation
import Network
import Security

/// Loopback HTTP/HTTPS proxy and DNS responder for `<container>.kiln.local`.
///
/// Everything listens on 127.0.0.1 only. The HTTP proxy routes a request to the
/// host port that the matching container already published, taken from the
/// current inventory snapshot; the request never chooses its own upstream. The
/// DNS responder answers A 127.0.0.1 only for names Kiln knows. HTTPS is offered
/// only after the user installed the local CA.
@MainActor
final class DomainsProxy: ObservableObject {
    enum Status: Equatable {
        case stopped
        case starting
        case running(port: UInt16)
        case failed(String)
        case unavailable(String)

        var text: String {
            switch self {
            case .stopped: "Stopped"
            case .starting: "Starting…"
            case .running(let port): "Running on 127.0.0.1:\(port)"
            case .failed(let message): "Failed: \(message)"
            case .unavailable(let message): message
            }
        }
    }

    enum DNSStatus: Equatable {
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
    nonisolated static let httpsPort: UInt16 = 18443
    nonisolated static let dnsPort: UInt16 = 15353

    @Published private(set) var status: Status = .stopped
    @Published private(set) var httpsStatus: Status = .stopped
    @Published private(set) var dnsStatus: DNSStatus = .stopped
    /// Names the proxy can currently route, for copyable URLs in Settings.
    @Published private(set) var domainNames: [String] = []
    /// Custom base domain suffix (defaults to `kiln.local`).
    @Published var baseDomain: String = DomainHost.defaultBase
    private var currentHosts: [String: [UInt16]] = [:]

    func ports(for name: String) -> [UInt16] {
        currentHosts[name.lowercased()] ?? []
    }

    /// Builds a preview URL for a container (and optional specific published port),
    /// automatically omitting `:80` for HTTP and `:443` for HTTPS.
    nonisolated static func previewURL(
        for name: String,
        port: UInt16? = nil,
        scheme: String,
        listenPort: UInt16,
        base: String = DomainHost.defaultBase
    ) -> String {
        let hostPrefix = port.map { "\($0).\(name.lowercased())" } ?? name.lowercased()
        let isDefaultPort = (scheme == "http" && listenPort == 80)
            || (scheme == "https" && listenPort == 443)
        let suffix = isDefaultPort ? "" : ":\(listenPort)"
        return "\(scheme)://\(hostPrefix).\(base)\(suffix)"
    }

    private var server: ProxyServer?
    private var httpsServer: ProxyServer?
    private var dnsServer: DNSServer?
    private var containers: [Item] = []

    private init() {}

    /// Replaces the routing snapshot. Called when the proxy starts and again
    /// whenever the container inventory changes; there is no polling.
    func update(containers: [Item]) {
        self.containers = containers
        let hosts = Self.hostMap(containers)
        let activeBase = DomainHost.normalizeBase(baseDomain) ?? DomainHost.defaultBase
        currentHosts = hosts
        server?.updateBaseDomain(activeBase)
        server?.updateHosts(hosts)
        httpsServer?.updateBaseDomain(activeBase)
        httpsServer?.updateHosts(hosts)
        let nextDomainNames = hosts.keys.sorted()
        if domainNames != nextDomainNames {
            domainNames = nextDomainNames
        }
        dnsServer?.update(names: Self.dnsNames(containers, base: activeBase))
    }

    func start(port: UInt16 = DomainsProxy.defaultPort, httpsPort: UInt16 = DomainsProxy.httpsPort) {
        startHTTP(port: port)
        startDNS()
        startHTTPS(port: httpsPort)
    }

    /// Stops every listener. Used after install/uninstall so a new certificate
    /// or resolver state is picked up without a relaunch.
    func restart(port: UInt16 = DomainsProxy.defaultPort, httpsPort: UInt16 = DomainsProxy.httpsPort) {
        stop()
        start(port: port, httpsPort: httpsPort)
    }

    private func startHTTP(port: UInt16) {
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

    private func startHTTPS(port: UInt16 = DomainsProxy.httpsPort) {
        guard httpsServer == nil else { return }
        guard let identity = DomainCertificates.loadIdentity() else {
            httpsStatus = .unavailable("Install the local CA to enable HTTPS")
            return
        }
        httpsStatus = .starting
        let server = ProxyServer(
            port: port, hosts: Self.hostMap(containers), identity: identity
        ) { [weak self] event in
            Task { @MainActor in self?.handleHTTPS(event) }
        }
        do {
            try server.start()
            httpsServer = server
        } catch {
            httpsStatus = .failed(error.localizedDescription)
        }
    }

    private func startDNS() {
        guard dnsServer == nil else { return }
        dnsStatus = .starting
        let dns = DNSServer(port: Self.dnsPort, names: Self.dnsNames(containers)) { [weak self] event in
            Task { @MainActor in self?.handleDNS(event) }
        }
        do {
            try dns.start()
            dnsServer = dns
        } catch {
            dnsStatus = .failed(error.localizedDescription)
        }
    }

    func stop() {
        server?.stop()
        server = nil
        status = .stopped
        httpsServer?.stop()
        httpsServer = nil
        httpsStatus = .stopped
        dnsServer?.stop()
        dnsServer = nil
        dnsStatus = .stopped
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

    private func handleHTTPS(_ event: ProxyServer.Event) {
        guard httpsServer != nil else { return }
        switch event {
        case .ready(let port):
            httpsStatus = .running(port: port)
        case .failed(let message):
            httpsStatus = .failed(message)
            httpsServer?.stop()
            httpsServer = nil
        }
    }

    private func handleDNS(_ event: DNSServer.Event) {
        guard dnsServer != nil else { return }
        switch event {
        case .ready(let port):
            dnsStatus = .running(port: port)
        case .failed(let message):
            dnsStatus = .failed(message)
            dnsServer?.stop()
            dnsServer = nil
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
            map[item.name.lowercased()] = ports
        }
        return map
    }

    /// Names the DNS responder answers. Every known container is included,
    /// even a stopped one: a bookmark should reach the proxy's 503 page rather
    /// than time out. The apex is resolved only to reach the proxy index.
    /// Containers with multiple published ports also get `<port>.<name>.<base>`.
    nonisolated static func dnsNames(_ containers: [Item], base: String = DomainHost.defaultBase) -> Set<String> {
        var names: Set<String> = [base]
        for item in containers {
            let label = item.name.lowercased()
            guard !label.isEmpty else { continue }
            names.insert(label + "." + base)
            let ports = (item.localPorts ?? []).filter { $0 > 0 }
            if ports.count > 1 {
                for port in ports {
                    names.insert("\(port).\(label).\(base)")
                }
            }
        }
        return names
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
        case invalidIdentity

        var errorDescription: String? {
            switch self {
            case .invalidPort: "The proxy port is invalid."
            case .invalidIdentity: "The local certificate could not be loaded."
            }
        }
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
    private let identity: SecIdentity?
    private let onEvent: @Sendable (Event) -> Void
    private var listener: NWListener?
    private var hosts: [String: [UInt16]]
    private var baseDomain: String
    private var bridges: [ObjectIdentifier: Bridge] = [:]

    init(port: UInt16, hosts: [String: [UInt16]], identity: SecIdentity? = nil,
         baseDomain: String = DomainHost.defaultBase,
         onEvent: @escaping @Sendable (Event) -> Void) {
        self.port = port
        self.identity = identity
        self.hosts = hosts
        self.baseDomain = baseDomain
        self.onEvent = onEvent
    }

    func updateHosts(_ hosts: [String: [UInt16]]) {
        queue.async { self.hosts = hosts }
    }

    func updateBaseDomain(_ base: String) {
        queue.async { self.baseDomain = base }
    }

    func start() throws {
        guard let nwPort = NWEndpoint.Port(rawValue: port) else {
            throw ProxyError.invalidPort
        }
        // A fresh parameters object, not the shared `NWParameters.tcp`
        // default: setting the local endpoint must not leak into outgoing
        // connections. With an identity the listener terminates TLS and the
        // upstream connection below stays plaintext.
        let parameters: NWParameters
        if let identity {
            guard let secIdentity = sec_identity_create(identity) else {
                throw ProxyError.invalidIdentity
            }
            let tls = NWProtocolTLS.Options()
            sec_protocol_options_set_local_identity(tls.securityProtocolOptions, secIdentity)
            parameters = NWParameters(tls: tls, tcp: NWProtocolTCP.Options())
        } else {
            parameters = NWParameters(tls: nil, tcp: NWProtocolTCP.Options())
        }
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
        guard let host = DomainHost.parse(hostValue, base: baseDomain) else {
            respond(bridge, status: 400, reason: "Bad Request",
                    body: "The Host header is not a valid Kiln domain.")
            return
        }
        var resolvedLabel = host.label
        var subdomainPort: UInt16?
        if hosts[resolvedLabel] == nil, let dot = host.label.firstIndex(of: ".") {
            let prefix = host.label[..<dot]
            let rest = String(host.label[host.label.index(after: dot)...])
            if prefix.allSatisfy(\.isNumber), let parsed = UInt16(prefix), parsed > 0,
               hosts[rest] != nil {
                resolvedLabel = rest
                subdomainPort = parsed
            }
        }
        guard let ports = hosts[resolvedLabel], let first = ports.first else {
            respond(bridge, status: 404, reason: "Not Found",
                    body: "No running container is published as \(host.label).kiln.local.")
            return
        }
        // A client-supplied port (either via `<port>.<name>.kiln.local` or the
        // Host header port) is honored only when the container already publishes
        // it; otherwise the first published port is used. The request can never
        // select an arbitrary upstream port.
        let requestedPort = subdomainPort ?? host.port
        let port = requestedPort.flatMap { ports.contains($0) ? $0 : nil } ?? first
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

/// Loopback DNS responder for `kiln.local` on 127.0.0.1:15353.
///
/// UDP and TCP share one answer path built on the pure `DNSMessage` codec in
/// Inventory.swift. All mutable state stays on one serial queue, and every
/// packet is bounded, so malformed input is dropped instead of crashing.
final class DNSServer: @unchecked Sendable {
    enum Event: Sendable {
        case ready(UInt16)
        case failed(String)
    }

    enum DNSError: LocalizedError {
        case invalidPort
        case socket(String)

        var errorDescription: String? {
            switch self {
            case .invalidPort: "The DNS port is invalid."
            case .socket(let message): message
            }
        }
    }

    private final class TCPClient {
        let connection: NWConnection
        var buffer = Data()
        var queries = 0
        var closed = false

        init(_ connection: NWConnection) {
            self.connection = connection
        }
    }

    private static let maxTCPClients = 32
    private static let maxTCPQueries = 8

    private let queue = DispatchQueue(label: "com.kiln.domains-dns")
    private let port: UInt16
    private let onEvent: @Sendable (Event) -> Void
    private var udpSource: DispatchSourceRead?
    private var tcp: NWListener?
    private var names: Set<String>
    private var clients: [ObjectIdentifier: TCPClient] = [:]
    private var udpReady = false
    private var tcpReady = false
    private var reported = false

    init(port: UInt16, names: Set<String>,
         onEvent: @escaping @Sendable (Event) -> Void) {
        self.port = port
        self.names = names
        self.onEvent = onEvent
    }

    func update(names: Set<String>) {
        queue.async { self.names = names }
    }

    func start() throws {
        guard let nwPort = NWEndpoint.Port(rawValue: port) else {
            throw DNSError.invalidPort
        }
        try startUDP()

        let tcpParameters = NWParameters(tls: nil, tcp: NWProtocolTCP.Options())
        tcpParameters.allowLocalEndpointReuse = true
        tcpParameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: nwPort)
        let tcp = try NWListener(using: tcpParameters)
        self.tcp = tcp
        tcp.stateUpdateHandler = { [weak self] state in self?.listener(state) }
        tcp.newConnectionHandler = { [weak self] connection in self?.acceptTCP(connection) }
        tcp.start(queue: queue)
    }

    func stop() {
        queue.async {
            self.udpSource?.cancel()
            self.udpSource = nil
            self.tcp?.cancel()
            self.tcp = nil
            for client in self.clients.values {
                client.connection.cancel()
            }
            self.clients.removeAll()
        }
    }

    private func listener(_ state: NWListener.State) {
        switch state {
        case .ready:
            tcpReady = true
            reportIfReady()
        case .failed(let error):
            if !reported {
                reported = true
                onEvent(.failed(error.localizedDescription))
            }
        default:
            break
        }
    }

    private func reportIfReady() {
        guard udpReady, tcpReady, !reported else { return }
        reported = true
        onEvent(.ready(port))
    }

    // MARK: - UDP

    /// A plain BSD datagram socket bound to loopback. It gives one datagram per
    /// read and an exact source address for the reply, without a connection
    /// object per client.
    private func startUDP() throws {
        let fd = socket(AF_INET, SOCK_DGRAM, 0)
        guard fd >= 0 else { throw DNSError.socket("Could not open the DNS socket.") }
        var yes: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
        setsockopt(fd, SOL_SOCKET, SO_REUSEPORT, &yes, socklen_t(MemoryLayout<Int32>.size))

        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        guard inet_pton(AF_INET, "127.0.0.1", &address.sin_addr) == 1 else {
            close(fd)
            throw DNSError.socket("Could not parse the loopback address.")
        }
        let bound = withUnsafePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bound == 0 else {
            close(fd)
            throw DNSError.socket("Could not bind 127.0.0.1:\(port).")
        }

        let source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: queue)
        source.setEventHandler { [weak self] in self?.readUDP(fd) }
        source.setCancelHandler { close(fd) }
        source.resume()
        udpSource = source
        udpReady = true
        reportIfReady()
    }

    private func readUDP(_ fd: Int32) {
        var buffer = [UInt8](repeating: 0, count: DNSMessage.maxPacket)
        var storage = sockaddr_storage()
        var length = socklen_t(MemoryLayout<sockaddr_storage>.size)
        let count = buffer.withUnsafeMutableBytes { bytes in
            withUnsafeMutablePointer(to: &storage) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { address in
                    recvfrom(fd, bytes.baseAddress, bytes.count, 0, address, &length)
                }
            }
        }
        guard count > 0, count <= DNSMessage.maxPacket,
              let reply = reply(Array(buffer[0..<count]))
        else { return }
        withUnsafePointer(to: &storage) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { address in
                _ = reply.withUnsafeBytes { bytes in
                    sendto(fd, bytes.baseAddress, bytes.count, 0, address, length)
                }
            }
        }
    }

    // MARK: - TCP

    private func acceptTCP(_ connection: NWConnection) {
        guard clients.count < Self.maxTCPClients else {
            connection.cancel()
            return
        }
        let client = TCPClient(connection)
        clients[ObjectIdentifier(connection)] = client
        connection.stateUpdateHandler = { [weak self, weak client] state in
            guard let self, let client else { return }
            switch state {
            case .failed, .cancelled:
                self.closeTCP(client)
            default:
                break
            }
        }
        connection.start(queue: queue)
        readTCP(client)
    }

    private func readTCP(_ client: TCPClient) {
        guard !client.closed else { return }
        client.connection.receive(minimumIncompleteLength: 1, maximumLength: DNSMessage.maxPacket) {
            [weak self, weak client] data, _, isComplete, error in
            guard let self, let client, !client.closed else { return }
            if let data { client.buffer.append(data) }
            // Two-byte length prefix plus one bounded message.
            if client.buffer.count > DNSMessage.maxPacket + 2 {
                self.closeTCP(client)
                return
            }
            while client.buffer.count >= 2 {
                let length = Int(client.buffer[client.buffer.startIndex]) << 8
                    | Int(client.buffer[client.buffer.index(after: client.buffer.startIndex)])
                guard length > 0, length <= DNSMessage.maxPacket else {
                    self.closeTCP(client)
                    return
                }
                guard client.buffer.count >= 2 + length else { break }
                let start = client.buffer.index(client.buffer.startIndex, offsetBy: 2)
                let end = client.buffer.index(start, offsetBy: length)
                let message = Array(client.buffer[start..<end])
                client.buffer.removeFirst(2 + length)
                client.queries += 1
                if let reply = self.reply(message) {
                    var framed = Data([
                        UInt8((reply.count >> 8) & 0xFF), UInt8(reply.count & 0xFF),
                    ])
                    framed.append(contentsOf: reply)
                    client.connection.send(content: framed, completion: .contentProcessed { _ in })
                }
                if client.queries >= Self.maxTCPQueries {
                    self.closeTCP(client)
                    return
                }
            }
            if isComplete || error != nil {
                self.closeTCP(client)
                return
            }
            self.readTCP(client)
        }
    }

    private func closeTCP(_ client: TCPClient) {
        guard !client.closed else { return }
        client.closed = true
        client.connection.stateUpdateHandler = nil
        client.connection.cancel()
        clients[ObjectIdentifier(client.connection)] = nil
    }

    // MARK: - Answering

    private func reply(_ bytes: [UInt8]) -> [UInt8]? {
        guard let message = DNSMessage(bytes: bytes) else { return nil }
        let answer = DNSMessage.answer(for: message.question, known: names)
        let response = message.response(answer)
        return response.isEmpty ? nil : response
    }
}
