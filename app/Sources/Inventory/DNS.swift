import Foundation

struct DomainHost: Equatable, Sendable {
    static let defaultBase = "kiln.local"
    static let base = defaultBase

    let label: String
    let port: UInt16?

    static func normalizeBase(_ raw: String) -> String? {
        var cleaned = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if cleaned.hasPrefix(".") { cleaned.removeFirst() }
        if cleaned.hasSuffix(".") { cleaned.removeLast() }
        guard !cleaned.isEmpty, cleaned.utf8.count <= 180,
              cleaned.utf8.allSatisfy({ $0 < 0x80 }),
              cleaned.first != ".", cleaned.last != ".",
              !cleaned.contains(".."),
              cleaned.allSatisfy({
                  $0.isLowercase || $0.isNumber || $0 == "-" || $0 == "."
              })
        else { return nil }
        return cleaned
    }

    static func parse(_ raw: String, base: String = DomainHost.defaultBase) -> DomainHost? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 253,
              trimmed.utf8.allSatisfy({ $0 < 0x80 })
        else { return nil }
        let lowered = trimmed.lowercased()
        guard !lowered.contains(where: { " \t\r\n@/\\[]%".contains($0) }) else { return nil }

        var name = lowered
        var port: UInt16?
        if let colon = name.lastIndex(of: ":") {
            let text = name[name.index(after: colon)...]
            guard !text.isEmpty, text.allSatisfy(\.isNumber),
                  let value = UInt16(text), value > 0
            else { return nil }
            port = value
            name = String(name[..<colon])
            // A second colon means an IPv6 literal or a malformed authority.
            guard !name.contains(":") else { return nil }
        }
        if name.hasSuffix(".") { name.removeLast() }

        let suffix = "." + base
        guard name.hasSuffix(suffix) else { return nil }
        let label = String(name.dropLast(suffix.count))
        guard !label.isEmpty, label.utf8.count <= 63,
              label.first != ".", label.last != ".",
              label.allSatisfy({
                  $0.isLowercase || $0.isNumber || $0 == "-" || $0 == "_" || $0 == "."
              })
        else { return nil }
        return DomainHost(label: label, port: port)
    }
}

/// Pure DNS wire codec for Kiln's loopback responder.
///
/// Kept in this file because the inventory test binary compiles only
/// Inventory.swift and InventoryTests.swift. It performs no I/O: the caller
/// hands it a bounded packet and decides whether to send the reply. Every read
/// is bounds-checked, compression pointers must point backwards, and the
/// answer is capped, so malformed input is a clean drop instead of a crash.
struct DNSMessage: Equatable, Sendable {
    static let maxPacket = 4096
    static let base = "kiln.local"

    struct Question: Equatable, Sendable {
        /// Lowercase presentation form without the trailing dot.
        let name: String
        /// Labels exactly as received (case preserved), without the root label.
        let labels: [[UInt8]]
        let type: UInt16
        let qclass: UInt16
        /// False for non-ASCII bytes, empty labels or other non-hostname text.
        let validName: Bool

        var isApex: Bool { name == DNSMessage.base }

        var isUnderBase: Bool {
            name == DNSMessage.base || name.hasSuffix("." + DNSMessage.base)
        }
    }

    enum Answer: Equatable, Sendable {
        case address      // A 127.0.0.1
        case noData       // NOERROR, no answer
        case notFound     // NXDOMAIN
        case refused      // REFUSED
        case notImplemented
    }

    let id: UInt16
    let flags: UInt16
    let question: Question
    let hasOPT: Bool
    let ednsVersion: UInt8

    init?(bytes: [UInt8]) {
        guard bytes.count >= 12, bytes.count <= Self.maxPacket else { return nil }
        func u16(_ offset: Int) -> UInt16? {
            guard offset >= 0, offset + 1 < bytes.count else { return nil }
            return UInt16(bytes[offset]) << 8 | UInt16(bytes[offset + 1])
        }
        guard let id = u16(0), let flags = u16(2),
              let qdcount = u16(4), let ancount = u16(6),
              let nscount = u16(8), let arcount = u16(10)
        else { return nil }
        // Queries only: not a response, not truncated, opcode QUERY, exactly
        // one question and the obsolete Z bit clear.
        guard flags & 0x8000 == 0, flags & 0x0200 == 0,
              flags & 0x0040 == 0, (flags >> 11) & 0xF == 0,
              qdcount == 1
        else { return nil }

        var offset = 12
        guard let (labels, afterName) = Self.readName(bytes, at: offset) else { return nil }
        offset = afterName
        guard let type = u16(offset), let qclass = u16(offset + 2) else { return nil }
        offset += 4

        var hasOPT = false
        var ednsVersion: UInt8 = 0
        let records = Int(ancount) + Int(nscount) + Int(arcount)
        // A query needs no records; anything beyond a small bound is malformed.
        guard records <= 16 else { return nil }
        for _ in 0..<records {
            guard let (_, next) = Self.readName(bytes, at: offset) else { return nil }
            offset = next
            guard offset + 10 <= bytes.count else { return nil }
            let rtype = UInt16(bytes[offset]) << 8 | UInt16(bytes[offset + 1])
            let ttl = UInt32(bytes[offset + 4]) << 24
                | UInt32(bytes[offset + 5]) << 16
                | UInt32(bytes[offset + 6]) << 8
                | UInt32(bytes[offset + 7])
            let rdlength = Int(bytes[offset + 8]) << 8 | Int(bytes[offset + 9])
            offset += 10
            guard offset + rdlength <= bytes.count else { return nil }
            if rtype == 41 {
                guard !hasOPT else { return nil }
                hasOPT = true
                ednsVersion = UInt8((ttl >> 16) & 0xFF)
            }
            offset += rdlength
        }

        let name = labels.map { String(decoding: $0, as: UTF8.self).lowercased() }
            .joined(separator: ".")
        let validName = !labels.isEmpty && labels.allSatisfy { label in
            !label.isEmpty && label.allSatisfy { byte in
                (byte >= 0x30 && byte <= 0x39)      // 0-9
                    || (byte >= 0x41 && byte <= 0x5A) // A-Z
                    || (byte >= 0x61 && byte <= 0x7A) // a-z
                    || byte == 0x2D                    // -
                    || byte == 0x5F                    // _
            }
        }
        self.id = id
        self.flags = flags
        self.question = Question(
            name: name, labels: labels, type: type, qclass: qclass, validName: validName
        )
        self.hasOPT = hasOPT
        self.ednsVersion = ednsVersion
    }

    /// Reads one possibly-compressed name. Pointers must point strictly
    /// backwards, stay inside the packet, and take at most 16 jumps.
    private static func readName(_ bytes: [UInt8], at start: Int)
        -> ([[UInt8]], Int)? {
        var labels: [[UInt8]] = []
        var offset = start
        var next: Int?
        var jumps = 0
        var total = 0
        while true {
            guard offset >= 0, offset < bytes.count else { return nil }
            let length = Int(bytes[offset])
            if length == 0 {
                return (labels, next ?? offset + 1)
            }
            if length & 0xC0 == 0xC0 {
                guard offset + 1 < bytes.count else { return nil }
                let pointer = (length & 0x3F) << 8 | Int(bytes[offset + 1])
                guard pointer < offset, pointer < bytes.count, jumps < 16 else { return nil }
                if next == nil { next = offset + 2 }
                offset = pointer
                jumps += 1
                continue
            }
            guard length & 0xC0 == 0, length <= 63,
                  offset + 1 + length <= bytes.count
            else { return nil }
            total += length + 1
            guard total <= 255, labels.count < 128 else { return nil }
            labels.append(Array(bytes[(offset + 1)..<(offset + 1 + length)]))
            offset += 1 + length
        }
    }

    /// The allowlist decision. Matching is exact and case-insensitive; the
    /// suffix test is on a label boundary, so `evilkiln.local` is refused.
    static func answer(for question: Question, known: Set<String>,
                       serveIndex: Bool = true) -> Answer {
        guard question.qclass == 1 else { return .refused }
        if question.type == 251 || question.type == 252 { return .refused } // IXFR/AXFR
        guard question.validName else {
            return question.name.hasSuffix("." + base) ? .notFound : .refused
        }
        guard question.isUnderBase else { return .refused }
        let knownName = question.isApex || known.contains(question.name)
        switch question.type {
        case 1: // A
            if question.isApex { return serveIndex ? .address : .notFound }
            return known.contains(question.name) ? .address : .notFound
        case 28: // AAAA: always NODATA so clients fall back to A, never ::1
            return .noData
        default:
            return knownName ? .noData : .notFound
        }
    }

    /// Encodes a reply that echoes the id, RD/CD and the question exactly.
    /// Returns an empty array when the reply would exceed the packet cap.
    func response(_ answer: Answer) -> [UInt8] {
        let badVersion = hasOPT && ednsVersion > 0
        let effective: Answer = badVersion ? .noData : answer
        let authoritative = !badVersion && (effective == .noData || effective == .notFound)
        let rcode: UInt16
        if badVersion {
            rcode = 0
        } else {
            switch effective {
            case .address, .noData: rcode = 0
            case .notFound: rcode = 3
            case .refused: rcode = 5
            case .notImplemented: rcode = 4
            }
        }

        var out: [UInt8] = []
        out.reserveCapacity(256)
        func u16(_ value: UInt16) {
            out.append(UInt8(value >> 8))
            out.append(UInt8(value & 0xFF))
        }
        func u32(_ value: UInt32) {
            out.append(UInt8((value >> 24) & 0xFF))
            out.append(UInt8((value >> 16) & 0xFF))
            out.append(UInt8((value >> 8) & 0xFF))
            out.append(UInt8(value & 0xFF))
        }
        func name(_ labels: [[UInt8]]) {
            for label in labels {
                out.append(UInt8(label.count))
                out.append(contentsOf: label)
            }
            out.append(0)
        }

        var responseFlags: UInt16 = 0x8000 | (flags & 0x0100) | (flags & 0x0010)
        if authoritative { responseFlags |= 0x0400 }
        responseFlags |= rcode

        u16(id)
        u16(responseFlags)
        u16(1) // QDCOUNT
        u16(effective == .address && !badVersion ? 1 : 0)
        u16(authoritative ? 1 : 0)
        u16(hasOPT ? 1 : 0)
        name(question.labels)
        u16(question.type)
        u16(question.qclass)

        if effective == .address && !badVersion {
            u16(0xC00C) // the question name at offset 12
            u16(1)      // A
            u16(1)      // IN
            u32(1)      // TTL
            u16(4)
            out.append(contentsOf: [127, 0, 0, 1])
        }
        if authoritative {
            let baseLabels = Self.base.split(separator: ".").map { Array($0.utf8) }
            name(baseLabels) // SOA owner
            u16(6)           // SOA
            u16(1)
            u32(1)
            let rdataStart = out.count
            u16(0) // placeholder for RDLENGTH
            name(baseLabels) // MNAME
            name([Array("hostmaster".utf8)] + baseLabels) // RNAME
            u32(1)    // serial
            u32(3600) // refresh
            u32(600)  // retry
            u32(86400) // expire
            u32(1)    // minimum, the negative-cache TTL
            let rdataLength = UInt16(out.count - rdataStart - 2)
            out[rdataStart] = UInt8(rdataLength >> 8)
            out[rdataStart + 1] = UInt8(rdataLength & 0xFF)
        }
        if hasOPT {
            out.append(0) // root name
            u16(41)
            u16(1232)
            u32(badVersion ? (1 << 24) : 0)
            u16(0)
        }
        return out.count <= Self.maxPacket ? out : []
    }
}

/// One forwarded port in a devcontainer plan. Field names match the engine's
/// `ports` objects; all are optional at decode time so one malformed entry
/// cannot sink the whole reply.
