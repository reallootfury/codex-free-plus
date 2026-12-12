import Foundation
import Darwin

func parsedPortOverride(_ value: String) -> Int? {
    guard !value.isEmpty, value.utf8.count <= 5,
          value.utf8.allSatisfy({ (48...57).contains($0) }),
          let port = Int(value), (1024...65535).contains(port) else { return nil }
    return port
}

func portArguments(_ value: String) -> [String]? {
    if value.isEmpty { return [] }
    return parsedPortOverride(value).map { ["--port", String($0)] }
}

// Profiles reference existing configuration files; they never copy credentials.
struct SavedBridgeProfile: Codable, Equatable, Identifiable {
    let name: String
    let project: String
    let configuration: String
    let executable: String
    let port: String
    let capture: String
    var id: String { name }
    var valid: Bool {
        !name.isEmpty && name.utf8.count <= 64 &&
        name == name.trimmingCharacters(in: .whitespacesAndNewlines) &&
        !name.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) &&
        [project, configuration, executable].allSatisfy(Self.validPath) &&
        (capture.isEmpty || Self.validPath(capture)) && portArguments(port) != nil
    }
    private static func validPath(_ path: String) -> Bool {
        path.hasPrefix("/") && path.utf8.count <= 4096 &&
        !path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
    }
    static func decode(_ data: Data) -> [Self]? {
        guard data.count <= 512 * 1024,
              let profiles = try? JSONDecoder().decode([Self].self, from: data),
              profiles.count <= 16, profiles.allSatisfy({ $0.valid }),
              Set(profiles.map(\.name)).count == profiles.count else { return nil }
        return profiles
    }
}

struct BridgeConfigurationStamp: Equatable {
    let device: dev_t
    let inode: ino_t
    let size: off_t
    let modifiedSeconds: Int
    let modifiedNanoseconds: Int
    let changedSeconds: Int
    let changedNanoseconds: Int

    init?(_ path: String) {
        var info = stat()
        guard stat(path, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG else { return nil }
        device = info.st_dev
        inode = info.st_ino
        size = info.st_size
        modifiedSeconds = info.st_mtimespec.tv_sec
        modifiedNanoseconds = info.st_mtimespec.tv_nsec
        changedSeconds = info.st_ctimespec.tv_sec
        changedNanoseconds = info.st_ctimespec.tv_nsec
    }
}

// One advisory metadata entry for the currently inspected listener. A real
// start uses fresh bridge validation and a fresh socket probe.
actor BridgeListenerSnapshot {
    private var cached: (path: String, stamp: BridgeConfigurationStamp, port: Int?)?

    func port(_ path: String) -> Int? {
        guard let stamp = BridgeConfigurationStamp(path) else { cached = nil; return nil }
        if let cached, cached.path == path, cached.stamp == stamp { return cached.port }
        let port = configuredPort(path)
        if BridgeConfigurationStamp(path) == stamp { cached = (path, stamp, port) }
        return port
    }
}

enum BridgeProfileSlot: Hashable {
    case workspace
    case saved(String)
}

struct BridgeLaunchIdentity: Equatable {
    let port: Int
    // The tunnel ID is a resource identifier, kept only in the run registry.
    let tunnel: String?

    func conflicts(with other: Self) -> Bool {
        (port > 0 && port == other.port) || (tunnel != nil && tunnel == other.tunnel)
    }
}

struct BridgeSelection {
    let project: String
    let configuration: String
    let executable: String
    let port: String
    let capture: String
}

final class OwnedBridgeRun {
    let id = UUID()
    let process = Process()
    let pipe = Pipe()
    let selection: BridgeSelection
    let identity: BridgeLaunchIdentity
    var status = "Starting"
    var toolCount: Int?
    var events = [String]()
    var restart = false

    init(selection: BridgeSelection, identity: BridgeLaunchIdentity) {
        self.selection = selection
        self.identity = identity
    }

    func requestStop() {
        if process.isRunning { process.terminate() }
    }
}

struct BridgeProcessRegistry {
    private var owned = [BridgeProfileSlot: OwnedBridgeRun]()
    var count: Int { owned.count }
    var slots: [BridgeProfileSlot] { Array(owned.keys) }
    subscript(slot: BridgeProfileSlot) -> OwnedBridgeRun? { owned[slot] }

    func conflicts(_ identity: BridgeLaunchIdentity) -> Bool {
        owned.values.contains { $0.identity.conflicts(with: identity) }
    }

    mutating func reserve(_ run: OwnedBridgeRun, at slot: BridgeProfileSlot) -> Bool {
        guard owned[slot] == nil, !conflicts(run.identity) else { return false }
        owned[slot] = run
        return true
    }

    mutating func retire(_ slot: BridgeProfileSlot, launchID: UUID) -> OwnedBridgeRun? {
        guard owned[slot]?.id == launchID else { return nil }
        return owned.removeValue(forKey: slot)
    }
}

func configuredTunnelIdentity(_ path: String) -> String? {
    guard let file = FileHandle(forReadingAtPath: path) else { return nil }
    defer { try? file.close() }
    guard let raw = try? file.read(upToCount: 1024 * 1024 + 1), raw.count <= 1024 * 1024,
          let config = (try? JSONSerialization.jsonObject(with: raw)) as? [String: Any],
          let tunnel = config["openaiTunnel"] as? [String: Any], let id = tunnel["tunnelId"] as? String,
          id.hasPrefix("tunnel_"), id.utf8.count == 39,
          id.dropFirst(7).utf8.allSatisfy({ (48...57).contains($0) || (97...122).contains($0) }) else { return nil }
    return id
}

// Only the local UI calls this after a reveal confirmation. No CLI or logs.
func localConnectionKey(_ path: String, expectedTunnel: String, environment: [String: String] = ProcessInfo.processInfo.environment) -> String? {
    func readOwned(_ path: String, limit: Int, privateFile: Bool) -> Data? {
        let url = URL(fileURLWithPath: path)
        guard path.hasPrefix("/"), url.resolvingSymlinksInPath().path == url.standardizedFileURL.path else { return nil }
        let fd = Darwin.open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
        guard fd >= 0 else { return nil }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        defer { try? file.close() }
        var info = stat()
        guard fstat(fd, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG,
              info.st_uid == getuid(), info.st_size <= limit,
              !privateFile || (info.st_mode & 0o077) == 0,
              let raw = try? file.read(upToCount: limit + 1), raw.count <= limit else { return nil }
        return raw
    }
    guard !expectedTunnel.isEmpty, let raw = readOwned(path, limit: 1024 * 1024, privateFile: false),
          let config = (try? JSONSerialization.jsonObject(with: raw)) as? [String: Any],
          let tunnel = config["openaiTunnel"] as? [String: Any],
          tunnel["tunnelId"] as? String == expectedTunnel else { return nil }
    guard let reference = (tunnel["apiKeyRef"] ?? "env:CONTROL_PLANE_API_KEY") as? String else { return nil }
    let key: String?
    if reference.hasPrefix("env:") {
        key = environment[String(reference.dropFirst(4))]
    } else if reference.hasPrefix("file:") {
        key = readOwned(String(reference.dropFirst(5)), limit: 65536, privateFile: true)
            .flatMap { String(data: $0, encoding: .utf8) }?.trimmingCharacters(in: .whitespacesAndNewlines)
    } else { return nil }
    guard let key, !key.isEmpty, key.utf8.count <= 65536,
          key.utf8.allSatisfy({ (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95 }) else { return nil }
    return key
}

// Non-secret bounded discovery of the configured loopback endpoint.
// Never infer ownership or send credentials to an unknown listener.
func configuredPort(_ path: String, missingDefault: Int? = nil) -> Int? {
    let url = URL(fileURLWithPath: path)
    guard FileManager.default.fileExists(atPath: path) else { return missingDefault }
    guard (try? url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true,
          let file = try? FileHandle(forReadingFrom: url) else { return nil }
    defer { try? file.close() }
    guard let raw = try? file.read(upToCount: 1024 * 1024 + 1), raw.count <= 1024 * 1024,
          let value = (try? JSONSerialization.jsonObject(with: raw)) as? [String:Any] else { return nil }
    guard let candidate = value["port"] else { return 3000 }
    guard let number = candidate as? NSNumber,
          CFGetTypeID(number) != CFBooleanGetTypeID(),
          let port = Int(exactly: number.doubleValue), (0...65535).contains(port) else { return nil }
    return port
}

func portOccupied(_ port: Int?) -> Bool {
    guard let port, (1...65535).contains(port) else { return false }
    let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
    guard fd >= 0 else { return false }
    defer { Darwin.close(fd) }
    guard fcntl(fd, F_SETFL, O_NONBLOCK) == 0 else { return false }
    var address = sockaddr_in()
    address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    address.sin_family = sa_family_t(AF_INET)
    address.sin_port = in_port_t(port).bigEndian
    address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
    let result = withUnsafePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    if result == 0 { return true }
    guard errno == EINPROGRESS else { return false }
    var ready = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
    guard Darwin.poll(&ready, 1, 250) > 0 else { return false }
    var error: Int32 = 0
    var length = socklen_t(MemoryLayout<Int32>.size)
    return getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &length) == 0 && error == 0
}

// A busy port prevents launching, but does not identify which configuration
// a running bridge owns. Permission review must check process identity instead.
func explicitBridgeConfiguration(_ arguments: [String]) -> String? {
    var configuration: String?
    var index = 1
    while index < arguments.count {
        let arg = arguments[index]
        if arg == "--" { break }
        var value: String?
        if arg == "--config" {
            index += 1
            guard index < arguments.count else { return nil }
            value = arguments[index]
        } else if arg.hasPrefix("--config=") {
            value = String(arg.dropFirst("--config=".count))
        }
        if let value {
            guard configuration == nil, value.hasPrefix("/") else { return nil }
            configuration = URL(fileURLWithPath: value).resolvingSymlinksInPath().standardizedFileURL.path
        }
        index += 1
    }
    return configuration
}

func bridgeProcessArguments(_ pid: pid_t) -> [String]? {
    var maximum: Int32 = 0
    var size = MemoryLayout<Int32>.size
    guard sysctlbyname("kern.argmax", &maximum, &size, nil, 0) == 0,
          (4096...4_194_304).contains(Int(maximum)) else { return nil }
    var bytes = [UInt8](repeating: 0, count: Int(maximum))
    var mib = [CTL_KERN, KERN_PROCARGS2, pid]
    size = bytes.count
    guard sysctl(&mib, UInt32(mib.count), &bytes, &size, nil, 0) == 0,
          size > MemoryLayout<Int32>.size, size <= bytes.count else { return nil }
    let argc = Int(bytes.withUnsafeBytes { $0.loadUnaligned(as: Int32.self) })
    guard (1...4096).contains(argc) else { return nil }
    // Skip the executable path and its padding. Read argv only, never env.
    var index = MemoryLayout<Int32>.size
    while index < size && bytes[index] != 0 { index += 1 }
    while index < size && bytes[index] == 0 { index += 1 }
    var result = [String]()
    for _ in 0..<argc {
        let start = index
        while index < size && bytes[index] != 0 { index += 1 }
        guard index < size, let arg = String(bytes: bytes[start..<index], encoding: .utf8) else { return nil }
        result.append(arg)
        index += 1
    }
    return result
}

enum BridgeConfigurationActivity: Equatable {
    case stopped, running, uncertain
}

func bridgeConfigurationActivity(_ target: String, executables: [String],
                                 processList: String,
                                 arguments: (pid_t) -> [String]?) -> BridgeConfigurationActivity {
    let path = URL(fileURLWithPath: target).resolvingSymlinksInPath().standardizedFileURL.path
    let names = Set(executables.map { URL(fileURLWithPath: $0).lastPathComponent } + ["codex-free", "codex-free-plus"])
    var uncertain = false
    for line in processList.split(separator: "\n") {
        let fields = line.split(maxSplits: 1, whereSeparator: { $0.isWhitespace })
        guard fields.count == 2, let pid = pid_t(fields[0]) else { return .uncertain }
        guard pid != getpid(), names.contains(URL(fileURLWithPath: String(fields[1])).lastPathComponent) else { continue }
        guard let args = arguments(pid), let config = explicitBridgeConfiguration(args) else {
            uncertain = true
            continue
        }
        if config == path { return .running }
    }
    return uncertain ? .uncertain : .stopped
}

func externalBridgeConfigurationActivity(_ target: String, executables: [String]) -> BridgeConfigurationActivity {
    guard let listing = try? runUtility("/bin/ps", arguments: ["-axww", "-o", "pid=,comm="],
                                       retainedOutputLimit: 65_536),
          listing.status == 0, listing.text.utf8.count < 65_536 else { return .uncertain }
    return bridgeConfigurationActivity(target, executables: executables, processList: listing.text,
                                       arguments: bridgeProcessArguments)
}

// Settings are launch-time overrides only. Never persist credential material
// or change the selected configuration file.
struct BridgeTuning: Codable, Equatable {
    var enabled = false
    var profile = "balanced"
    var scanSlots = 8
    var batchJobs = 6
    var readJobs = 8
    var literalIndexFiles = 4096
    var repositoryIndexMib = 128
    var lspIdleMax = 2
    var lspIdleSeconds = 60
    var maxToolOutputTokens = 32768
    var adaptiveWorkers = true
    var telemetry = false
    var deferCatalogStartup: Bool?

    mutating func preset(_ name: String) {
        profile = name
        switch name {
        case "lightweight":
            scanSlots = 4; batchJobs = 2; readJobs = 4
            literalIndexFiles = 512; repositoryIndexMib = 32
            lspIdleMax = 1; lspIdleSeconds = 30; maxToolOutputTokens = 16384
        case "heavy":
            scanSlots = 10; batchJobs = 8; readJobs = 10
            literalIndexFiles = 8192; repositoryIndexMib = 256
            lspIdleMax = 3; lspIdleSeconds = 90; maxToolOutputTokens = 65536
        case "balanced":
            scanSlots = 8; batchJobs = 6; readJobs = 8
            literalIndexFiles = 4096; repositoryIndexMib = 128
            lspIdleMax = 2; lspIdleSeconds = 60; maxToolOutputTokens = 32768
        default: break
        }
        adaptiveWorkers = true
    }

    func arguments() -> [String] {
        guard enabled else { return [] }
        var values: [String: Any] = [
            "workloadProfile": profile, "scanSlots": scanSlots,
            "batchJobs": batchJobs, "readJobs": readJobs,
            "literalIndexFiles": literalIndexFiles, "repositoryIndexMib": repositoryIndexMib,
            "lspIdleMax": lspIdleMax, "lspIdleSeconds": lspIdleSeconds,
            "maxToolOutputTokens": maxToolOutputTokens, "adaptiveWorkers": adaptiveWorkers,
            "telemetry": telemetry
        ]
        if let deferCatalogStartup { values["deferCatalogStartup"] = deferCatalogStartup }
        guard let data = try? JSONSerialization.data(withJSONObject: values, options: [.sortedKeys]),
              let json = String(data: data, encoding: .utf8) else { return [] }
        return ["--performance-overrides", json]
    }
}

enum TranscriptAccess: String, CaseIterable, Identifiable {
    case configured = "Use configuration"
    case enabled = "Enable for this launch"
    case disabled = "Disable for this launch"
    var id: String { rawValue }
    var arguments: [String] {
        switch self {
        case .configured: return []
        case .enabled: return ["--transcript-access", "true"]
        case .disabled: return ["--transcript-access", "false"]
        }
    }
    var semanticArguments: [String] {
        switch self {
        case .configured: return []
        case .enabled: return ["--automatic-semantic-recall", "true"]
        case .disabled: return ["--automatic-semantic-recall", "false"]
        }
    }
}

struct BridgeReport: Codable, Equatable {
    let valid: Bool
    let version: String
    let platform: String
    let arch: String
    let nativeTools: Int
    let port: Int
    let tunnelConfigured: Bool
    let bearerConfigured: Bool
    let executionMode: String
    let allowedCommands: Int
    let readOnlyRootCount: Int?
    let profile: String
    let scanSlots: Int
    let batchJobs: Int
    let readJobs: Int
    let literalIndexFiles: Int
    let repositoryIndexMib: Int
    let adaptiveWorkers: Bool
    let deferCatalogStartup: Bool?
    let maxToolOutputTokens: Int?
    let transcriptAccess: Bool?
    let automaticSemanticRecall: Bool?
    let persistentMemoryEnabled: Bool?

    var safeToLaunch: Bool { valid && (tunnelConfigured || bearerConfigured) }

    static func parse(_ output: String) -> BridgeReport? {
        for line in output.split(whereSeparator: \.isNewline).reversed() {
            if line.hasPrefix("{"), let report = try? JSONDecoder().decode(BridgeReport.self, from: Data(line.utf8)) {
                return report
            }
        }
        return nil
    }
}

struct RecallProbeReport: Decodable, Equatable {
    struct EvidenceCounts: Decodable, Equatable {
        let taskMatches: Int
        let historyMatches: Int
        let transcriptMatches: Int
        let archiveNotes: Int
        let terminologyMatches: Int?
        let semanticMatches: Int?
        var valid: Bool {
            [taskMatches, historyMatches, transcriptMatches, archiveNotes].allSatisfy { (0...64).contains($0) } &&
                terminologyMatches.map { $0 >= 0 && $0 <= transcriptMatches } != false &&
                semanticMatches.map { $0 >= 0 && $0 <= transcriptMatches } != false &&
                (terminologyMatches ?? 0) + (semanticMatches ?? 0) <= transcriptMatches
        }
    }
    let localOnly: Bool
    let projectMemorySent: Bool
    let projectMemoryInPreview: Bool
    let contextBytes: Int
    let encodedInputBytes: Int
    let omittedPriorTurns: Int
    let compactedPriorTurns: Int
    let evidenceScope: String?
    let evidenceCounts: EvidenceCounts?
    let stemStatus: String?
    let semanticScanScope: String?
    let semanticOlderCandidateChunks: Int?

    private var validSemanticScope: Bool {
        switch semanticScanScope {
        case nil: return semanticOlderCandidateChunks == nil
        case "recent_index_window": return (evidenceCounts?.semanticMatches ?? 0) > 0 && (semanticOlderCandidateChunks ?? 0) == 0
        case "recent_and_lexical_candidates": return (evidenceCounts?.semanticMatches ?? 0) > 0 && (1...1024).contains(semanticOlderCandidateChunks ?? 0)
        default: return false
        }
    }

    static func parse(_ output: String, budget: Int) -> RecallProbeReport? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        for line in output.split(whereSeparator: \.isNewline).reversed() {
            guard line.hasPrefix("{"), let report = try? decoder.decode(Self.self, from: Data(line.utf8)),
                  report.localOnly, !report.projectMemorySent, report.contextBytes == budget,
                  report.encodedInputBytes >= 2, report.encodedInputBytes <= budget,
                  report.omittedPriorTurns >= 0, report.compactedPriorTurns >= 0,
                  report.evidenceCounts?.valid != false,
                  report.validSemanticScope,
                  report.stemStatus == nil || (report.stemStatus == "unavailable" && report.projectMemoryInPreview &&
                    ["transcript","context"].contains(report.evidenceScope ?? "")),
                  report.evidenceScope.map({ ["none","transcript","context"].contains($0) }) != false else { continue }
            return report
        }
        return nil
    }
}

struct MemoryHealth: Decodable, Equatable {
    struct Archive: Decodable, Equatable {
        let directory: String
        let exists: Bool
    }
    struct Working: Decodable, Equatable {
        let quotaBytes: Int64
        let payloadBytes: Int64?
        let recoverableNotes: Int?
        let hasPlan: Bool?
        let hasHandoff: Bool?
    }
    let transcriptsEnabled: Bool
    let persistentMemoryEnabled: Bool
    let recallAllowed: Bool
    let archiveRecallAllowed: Bool?
    let working: Working?
    let archive: Archive
    let transcriptRecords: Int?
    let conversations: Int?
    let browserRecords: Int?
    let browserConversations: Int?
    let browserMessageIds: Int?
    let browserEditedIds: Int?
    let browserUnrecognizedRecords: Int?
    let hostCompletenessVerified: Bool
    let archiveQuotaBytes: Int64?
    let databaseBytes: Int64?
    let reusablePageBytes: Int64?
    let overQuota: Bool?

    static func parse(_ output: String) -> MemoryHealth? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        for line in output.split(whereSeparator: \.isNewline).reversed() {
            guard line.hasPrefix("{"), let value = try? decoder.decode(Self.self, from: Data(line.utf8)),
                  value.archive.directory.hasPrefix("/"),
                  [value.transcriptRecords, value.conversations, value.browserRecords, value.browserConversations,
                   value.browserMessageIds,value.browserEditedIds,value.browserUnrecognizedRecords]
                    .allSatisfy({ $0.map { $0 >= 0 } ?? true }),
                  [value.archiveQuotaBytes,value.databaseBytes,value.reusablePageBytes]
                    .allSatisfy({ $0.map { $0 >= 0 } ?? true }),
                  value.working.map({ $0.quotaBytes >= 0 &&
                      ($0.payloadBytes.map { $0 >= 0 } ?? true) &&
                      ($0.recoverableNotes.map { $0 >= 0 } ?? true) }) ?? true else { continue }
            return value
        }
        return nil
    }
}

enum BridgeEvent: Equatable {
    case listening
    case ready
    case reconnecting
    case toolCount(Int)

    static func parse(_ line: String) -> BridgeEvent? {
        if line.hasPrefix("Codex Free MCP Bridge (Rust) running on http://") { return .listening }
        if line == "OpenAI Secure MCP Tunnel: ready" || line.hasPrefix("OpenAI Secure MCP Tunnel: restarted;") { return .ready }
        if line.hasPrefix("OpenAI Secure MCP Tunnel: restart attempt ") { return .reconnecting }
        if line.hasPrefix("Tools loaded ("), let end = line.firstIndex(of: ")"),
           let n = Int(line[line.index(line.startIndex, offsetBy: 14)..<end]), n >= 0 { return .toolCount(n) }
        return nil
    }
}

// Only curated lifecycle messages cross from the child's output into the GUI.
// No raw command output, bearer tokens or credential paths are retained.
final class EventReader: @unchecked Sendable {
    private let lineLimit = 4096
    private let lock = NSLock()
    private var pending = Data()
    private var dropping = false
    func feed(_ data: Data) -> [BridgeEvent] {
        lock.lock()
        defer { lock.unlock() }
        return data.withUnsafeBytes { chunk in
            guard let base = chunk.baseAddress else { return [] }
            var result = [BridgeEvent]()
            var offset = 0
            while offset < chunk.count {
                let start = base.advanced(by: offset)
                let newline = memchr(start, 10, chunk.count - offset)
                let length = newline.map { start.distance(to: $0) } ?? (chunk.count - offset)
                if !dropping {
                    let bytes = start.assumingMemoryBound(to: UInt8.self)
                    if length > lineLimit - pending.count {
                        pending.removeAll(keepingCapacity: true)
                        dropping = true
                    } else if newline != nil && pending.isEmpty {
                        // A complete line can be decoded from the pipe buffer directly.
                        if length > 0 && couldContainEvent(bytes[0]) {
                            let line = String(bytes: UnsafeBufferPointer(start: bytes, count: length), encoding: .utf8)
                            if let event = parse(line) { result.append(event) }
                        }
                    } else if length != 0 {
                        pending.append(bytes, count: length)
                    }
                }
                guard newline != nil else { break }
                if !dropping, let first = pending.first, couldContainEvent(first),
                   let event = parse(String(data: pending, encoding: .utf8)) {
                    result.append(event)
                }
                pending.removeAll(keepingCapacity: true)
                dropping = false
                offset += length + 1
            }
            return result
        }
    }

    // Curated event prefixes start with C, O or T. Preserve the existing
    // newline trimming and Unicode semantics by decoding all other possible
    // leading newline bytes and non-ASCII bytes through the original parser.
    private func couldContainEvent(_ first: UInt8) -> Bool {
        switch first {
        case 67, 79, 84, 10...13, 128...255: return true
        default: return false
        }
    }

    private func parse(_ line: String?) -> BridgeEvent? {
        guard let line else { return nil }
        return BridgeEvent.parse(line.trimmingCharacters(in: .newlines))
    }
}

struct BridgePaths {
    let root: URL
    let home: URL
    var checkout: URL {
        if FileManager.default.fileExists(atPath: root.appendingPathComponent("Cargo.toml").path) {
            return root
        }
        return root.appendingPathComponent("codex-free", isDirectory: true)
    }
    var binary: URL { checkout.appendingPathComponent("target/release/codex-free") }
    private var stagingRoot: URL { checkout.appendingPathComponent("target/staged-release", isDirectory: true) }
    var stagedRelease: URL? {
        let pointer = stagingRoot.appendingPathComponent("current")
        guard isRegularStagedFile(pointer),
              let values = try? pointer.resourceValues(forKeys: [.fileSizeKey]), values.fileSize == 17,
              let receipt = try? String(contentsOf: pointer, encoding: .utf8), receipt.hasSuffix("\n") else { return nil }
        let generation = String(receipt.dropLast())
        guard isReleaseGeneration(generation) else { return nil }
        let candidate = stagingRoot.appendingPathComponent(generation).appendingPathComponent("codex-free")
        guard canLaunch(candidate.path) else { return nil }
        return candidate
    }

    func canLaunch(_ path: String) -> Bool {
        guard path.hasPrefix("/"), FileManager.default.isExecutableFile(atPath: path) else { return false }
        let candidate = URL(fileURLWithPath: path).standardizedFileURL
        let root = stagingRoot.standardizedFileURL.path
        if !candidate.path.hasPrefix(root + "/") { return candidate.path != root }
        let generation = candidate.deletingLastPathComponent()
        let helper = generation.appendingPathComponent("codex-free-nl-embed")
        return candidate.lastPathComponent == "codex-free" && generation.deletingLastPathComponent().path == root
            && isReleaseGeneration(generation.lastPathComponent) && isRegularStagedFile(candidate)
            && isRegularStagedFile(helper) && FileManager.default.isExecutableFile(atPath: helper.path)
    }

    private func isReleaseGeneration(_ name: String) -> Bool {
        name.utf8.count == 16 && name.hasPrefix("release.") && name.utf8.dropFirst(8).allSatisfy {
            (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0)
        }
    }

    private func isRegularStagedFile(_ file: URL) -> Bool {
        guard file.standardizedFileURL.path == file.resolvingSymlinksInPath().standardizedFileURL.path,
              let values = try? file.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]) else { return false }
        return values.isRegularFile == true && values.isSymbolicLink != true
    }
    var configuration: URL {
        let local = home.appendingPathComponent(".codex-free/plus-local/mac-settings.json")
        return FileManager.default.isReadableFile(atPath: local.path)
            ? local : root.appendingPathComponent("mac-settings.json")
    }
    var debugCache: URL { checkout.appendingPathComponent("target/debug", isDirectory: true) }
    var portableServer: URL? {
        let candidate = Bundle.main.resourceURL?.appendingPathComponent("codex-free")
        return candidate.flatMap { FileManager.default.isExecutableFile(atPath: $0.path) ? $0 : nil }
    }
    var defaultProject: String {
        FileManager.default.fileExists(atPath: checkout.path) ? root.path : ""
    }
    var defaultConfig: String {
        FileManager.default.isReadableFile(atPath: configuration.path)
            ? configuration.path : home.appendingPathComponent(".codex-free/codex.config.json").path
    }
    var defaultExecutable: String { (portableServer ?? binary).path }
    var storageRoot: URL {
        FileManager.default.fileExists(atPath: root.path) ? root : Bundle.main.bundleURL
    }

    static var installed: BridgePaths {
        installed(in: FileManager.default.homeDirectoryForCurrentUser)
    }

    static func installed(in home: URL) -> BridgePaths {
        let current = BridgePaths(root: home.appendingPathComponent("codex-free-plus", isDirectory: true), home: home)
        let legacy = BridgePaths(root: home.appendingPathComponent("codex-free-transfer", isDirectory: true), home: home)
        let manifest = "Cargo.toml"
        let fm = FileManager.default
        if !fm.fileExists(atPath: current.checkout.appendingPathComponent(manifest).path),
           fm.fileExists(atPath: legacy.checkout.appendingPathComponent(manifest).path) {
            return legacy
        }
        return current
    }

    func restoreSavedPath(_ path: String) -> String {
        let fm = FileManager.default
        let legacyRoot = home.appendingPathComponent("codex-free-transfer", isDirectory: true).path
        let currentRoot = home.appendingPathComponent("codex-free-plus", isDirectory: true).path
        guard root.path == currentRoot, !fm.fileExists(atPath: path),
              let previous = [currentRoot, legacyRoot].first(where: { path == $0 || path.hasPrefix($0 + "/") })
        else { return path }
        let suffix = path.dropFirst(previous.count)
        let relocated: String
        if suffix == "/mac-settings.json" {
            relocated = configuration.path
        } else if suffix == "/codex-free" || suffix.hasPrefix("/codex-free/") {
            relocated = checkout.path + suffix.dropFirst("/codex-free".count)
        } else {
            relocated = currentRoot + suffix
        }
        return fm.fileExists(atPath: relocated) ? relocated : path
    }

    func environment(base: [String: String]) -> [String: String] {
        var env = base
        let candidates = ["/opt/homebrew/opt/python@3.13/libexec/bin",
                          base["PATH"] ?? "/usr/bin:/bin:/usr/sbin:/sbin",
                          "/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin",
                          home.appendingPathComponent(".cargo/bin").path,
                          home.appendingPathComponent(".local/bin").path,
                          "/opt/homebrew/opt/llvm/bin"]
        env["PATH"] = candidates.joined(separator: ":")
        env["CODEX_FREE_LINE_INDEX_DIR"] = home.appendingPathComponent(".codex-free/line-index").path
        return env
    }

    func cleanTargetIsSafe() -> Bool {
        let fm = FileManager.default
        // Restrict cleanup to the known installation checkout and its actual
        // Cargo target/debug directory; never accept a user-selected path.
        for url in [root, checkout, checkout.appendingPathComponent("target"), debugCache] {
            let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
            if url == debugCache && !fm.fileExists(atPath: url.path) {
                // A dangling symlink is not an absent cache.
                if values?.isSymbolicLink == true { return false }
                continue
            }
            guard values?.isDirectory == true, values?.isSymbolicLink != true,
                  url.resolvingSymlinksInPath().standardizedFileURL.path == url.standardizedFileURL.path else { return false }
        }
        return fm.fileExists(atPath: checkout.appendingPathComponent("Cargo.toml").path)
    }
}

struct UtilityResult {
    let status: Int32
    let text: String
}

// Only the installed, bundled helper produces these read-only plans.
// Never treat a project-provided string as a package-manager command.
enum CommandInventoryStatus: Equatable {
    case ready, missing, attention
}

struct CommandInventoryRow: Decodable, Identifiable {
    let command: String
    let availability: String
    let permission: String
    var package: String? = nil
    var action: String? = nil
    var id: String { command }
    var canGrant: Bool { availability == "Found on PATH" && permission == "Not granted" }
    var status: CommandInventoryStatus {
        if availability == "Not found" { return .missing }
        if availability == "Found on PATH" && permission == "Allowed" { return .ready }
        return .attention
    }

    static func parse(_ text: String) -> [Self]? {
        guard let rows = try? JSONDecoder().decode([Self].self, from: Data(text.utf8)),
              valid(rows) else { return nil }
        return rows
    }

    static func valid(_ rows: [Self]) -> Bool {
        rows.count <= 128 && Set(rows.map(\.command)).count == rows.count &&
              rows.allSatisfy({ !$0.command.isEmpty && $0.command.utf8.count <= 128 &&
                  ["Found on PATH", "Not found", "Unverified alias"].contains($0.availability) &&
                  ["Allowed", "Not granted", "Not verified"].contains($0.permission) &&
                  ($0.package?.utf8.count ?? 0) <= 128 && ($0.action?.utf8.count ?? 0) <= 256 })
    }
}

struct CommandReviewSnapshot: Decodable {
    let rows: [CommandInventoryRow]
    let plan: BrewProvisionPlan

    static func parse(_ text: String) -> Self? {
        guard let snapshot = try? JSONDecoder().decode(Self.self, from: Data(text.utf8)),
              CommandInventoryRow.valid(snapshot.rows) else { return nil }
        return snapshot
    }
}

struct MCPInventory: Decodable {
    struct Entry: Decodable, Identifiable {
        let index: Int
        let preset: String?
        let enabled: Bool?
        let transport: String
        let exposure: String
        let allowCount: Int?
        let excludeCount: Int?
        let startupTimeout: String
        let toolTimeout: String
        let issue: String?
        var id: Int { index }

        var displayState: String {
            guard issue == nil, let enabled else { return "Invalid" }
            return enabled ? "Enabled" : "Disabled"
        }

        var isValid: Bool {
            (preset == nil || preset == "Roblox Studio") &&
                ["stdio", "http", "unknown"].contains(transport) &&
                ["direct", "gateway", "catalog", "unknown"].contains(exposure) &&
                ["default", "configured", "invalid"].contains(startupTimeout) &&
                ["default", "configured", "invalid"].contains(toolTimeout) &&
                [allowCount, excludeCount].compactMap { $0 }.allSatisfy { (0...1_048_576).contains($0) }
        }
    }
    let rows: [Entry]
    let total: Int
    let truncated: Bool
    let issue: String?
    let names: [String?]?

    func localName(_ entry: Entry) -> String? {
        guard let names, names.indices.contains(entry.index - 1) else { return nil }
        return names[entry.index - 1]
    }

    var isValid: Bool {
        rows.count <= 128 && total >= rows.count &&
            (names == nil || names?.count == rows.count) &&
            truncated == (total > rows.count) &&
            rows.enumerated().allSatisfy { index, row in row.index == index + 1 && row.isValid }
    }

    static func parse(_ text: String) -> MCPInventory? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let report = try? decoder.decode(Self.self, from: Data(text.utf8)), report.isValid else { return nil }
        return report
    }
}

struct BrewProvisionPlan: Decodable, Equatable {
    let platform: String
    let profile: String
    let manager: String?
    let packages: [String]
    let steps: [[String]]
    let blocked: String?
    let requested_commands: [String]
    let remaining_unmapped: [String]
    let selected: [String]?

    static func parse(_ text: String) -> Self? {
        try? JSONDecoder().decode(Self.self, from: Data(text.utf8))
    }

    var installStep: [String]? {
        guard platform == "Darwin", ["essential", "build", "performance", "roblox", "web", "all"].contains(profile),
              manager == "brew", blocked == nil,
              selected.map({ !$0.isEmpty && $0.count <= 64 && $0 == requested_commands }) ?? true,
              !packages.isEmpty, packages.count <= 64, steps.count == 1,
              packages.allSatisfy({ name in
                  !name.isEmpty && !name.hasPrefix("-") && name.utf8.count <= 128 &&
                  name.utf8.allSatisfy { (48...57).contains($0) || (65...90).contains($0) ||
                    (97...122).contains($0) || [45, 46, 64, 95].contains($0) }
              }), let executable = steps[0].first, executable.hasPrefix("/"),
              URL(fileURLWithPath: executable).lastPathComponent == "brew",
              steps[0] == [executable, "install"] + packages else { return nil }
        return steps[0]
    }
}

func commandBulkInstallBlocker(busy: Bool, running: Bool) -> String? {
    if busy { return "Review or installation in progress." }
    return nil
}

func commandInstallBlocker(plan: BrewProvisionPlan?, busy: Bool, running: Bool) -> String? {
    if let blocker = commandBulkInstallBlocker(busy: busy, running: running) { return blocker }
    guard let plan else { return "Review command access to prepare an installation plan." }
    if let blocked = plan.blocked { return blocked }
    if plan.packages.isEmpty {
        return plan.remaining_unmapped.isEmpty ? "No mapped packages need installation for this profile." :
            "No automatic packages remain. Missing unmapped commands need manual setup or PATH repair."
    }
    if plan.installStep == nil { return "Installation plan unavailable; use Copy tool setup." }
    return nil
}

func runUtility(_ executable: String, arguments: [String], cwd: URL? = nil,
                environment: [String: String]? = nil, input: Data? = nil,
                retainedOutputLimit: Int = 16_384) throws -> UtilityResult {
    guard (1...65_536).contains(retainedOutputLimit) else { throw CocoaError(.fileWriteOutOfSpace) }
    let process = Process()
    process.executableURL = URL(fileURLWithPath: executable)
    process.arguments = arguments
    process.currentDirectoryURL = cwd
    process.environment = environment
    if let input = input {
        // Prefill a small pipe before launch, so no prompt is passed in
        // process arguments or written to a temporary file.
        guard input.count <= 1024 else { throw CocoaError(.fileWriteOutOfSpace) }
        let stdin = Pipe()
        try stdin.fileHandleForWriting.write(contentsOf: input)
        try stdin.fileHandleForWriting.close()
        process.standardInput = stdin
    } else {
        process.standardInput = FileHandle.nullDevice
    }
    let pipe = Pipe()
    process.standardOutput = pipe
    process.standardError = pipe
    try process.run()
    // Drain while the child runs and retain a bounded tail.
    var retained = Data()
    while let chunk = try pipe.fileHandleForReading.read(upToCount: 8192), !chunk.isEmpty {
        retained.append(chunk)
        if retained.count > retainedOutputLimit { retained.removeFirst(retained.count - retainedOutputLimit) }
    }
    process.waitUntilExit()
    return UtilityResult(status: process.terminationStatus, text: String(decoding: retained, as: UTF8.self))
}

func diskKiB(_ url: URL) -> Int64? {
    guard let result = try? runUtility("/usr/bin/du", arguments: ["-sk", url.path]), result.status == 0,
          let first = result.text.split(whereSeparator: { $0.isWhitespace }).first else { return nil }
    return Int64(first)
}
