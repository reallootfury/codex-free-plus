import Foundation
import Darwin

@main
struct CoreTests {
    static func check(_ condition: @autoclosure () -> Bool, _ message: String) {
        if !condition() {
            FileHandle.standardError.write(Data(("FAIL: " + message + "\n").utf8))
            exit(1)
        }
    }

    private static func listenFixture() -> Never {
        let socket = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        guard socket >= 0 else { exit(2) }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let bound = withUnsafeMutablePointer(to: &address) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(socket, $0, length) == 0 && Darwin.listen(socket, 8) == 0 &&
                    Darwin.getsockname(socket, $0, &length) == 0
            }
        }
        guard bound else { exit(2) }
        FileHandle.standardOutput.write(Data("\(UInt16(bigEndian: address.sin_port))\n".utf8))
        while true { _ = Darwin.pause() }
    }

    private static func launchFixture(_ run: OwnedBridgeRun) throws -> Int {
        run.process.executableURL = URL(fileURLWithPath: CommandLine.arguments[0]).standardizedFileURL
        run.process.arguments = ["--listener-fixture"]
        run.process.standardOutput = run.pipe
        try run.process.run()
        let output = run.pipe.fileHandleForReading.availableData
        guard let port = Int(String(decoding: output, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)) else {
            throw CocoaError(.fileReadCorruptFile)
        }
        return port
    }

    private static func processOwnership() throws {
        let cfg = BridgeSelection(project: "/fixture", configuration: "/fixture/config.json",
                                  executable: "/fixture/bridge", port: "", capture: "")
        let first = OwnedBridgeRun(selection: cfg, identity: BridgeLaunchIdentity(port: 0, tunnel: "first"))
        let second = OwnedBridgeRun(selection: cfg, identity: BridgeLaunchIdentity(port: 0, tunnel: "second"))
        let replacement = OwnedBridgeRun(selection: cfg, identity: first.identity)
        defer {
            for run in [first, second, replacement] { run.requestStop() }
        }
        var registry = BridgeProcessRegistry()
        check(registry.reserve(first, at: .workspace), "workspace server reserved")
        check(registry.reserve(second, at: .saved("Other")), "independent profile server reserved")
        check(!registry.reserve(replacement, at: .saved("Duplicate")), "same tunnel rejected at another slot")
        check(BridgeLaunchIdentity(port: 3000, tunnel: nil).conflicts(with: BridgeLaunchIdentity(port: 3000, tunnel: nil)),
              "same fixed port rejected")
        let port1 = try launchFixture(first)
        let port2 = try launchFixture(second)
        check(port1 != port2 && portOccupied(port1) && portOccupied(port2), "two owned listeners are live")
        registry[.workspace]?.requestStop()
        first.process.waitUntilExit()
        check(registry.retire(.workspace, launchID: first.id) === first, "selected identity retired")
        check(registry.reserve(replacement, at: .workspace), "selected slot can restart")
        let restartedPort = try launchFixture(replacement)
        check(registry.retire(.workspace, launchID: first.id) == nil, "late exit cannot retire the restart")
        check(portOccupied(restartedPort) && portOccupied(port2) && second.process.isRunning,
              "restarting one profile leaves the other listening")
        for slot in registry.slots { registry[slot]?.requestStop() }
        second.process.waitUntilExit()
        replacement.process.waitUntilExit()
        check(!portOccupied(port2) && !portOccupied(restartedPort), "stop all retires both owned listeners")
    }

    private static func benchManager(_ events: Bool) async throws {
        let samples = 7
        if events {
            let ordinary = "2026-12-11T00:00:00Z DEBUG codex_free::server: ordinary request trace " + String(repeating: "x", count: 140) + "\n"
            let chunk = Data((String(repeating: ordinary, count: 2000) + "Tools loaded (12): ready\n").utf8)
            var times = [Double]()
            for iteration in 0...samples {
                let reader = EventReader()
                let start = DispatchTime.now().uptimeNanoseconds
                for _ in 0..<50 { check(reader.feed(chunk) == [.toolCount(12)], "benchmark event parity") }
                let elapsed = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000
                if iteration > 0 { times.append(elapsed) }
            }
            print("Event stream 100000 ordinary lines + 50 lifecycle messages: median \(times.sorted()[samples / 2]) ms; samples \(times)")
        } else {
            let root = FileManager.default.temporaryDirectory.appendingPathComponent("cf-listener-" + UUID().uuidString)
            try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
            defer { try? FileManager.default.removeItem(at: root) }
            let path = root.appendingPathComponent("fixture.json")
            try JSONSerialization.data(withJSONObject: ["port": 8766, "fixture": String(repeating: "x", count: 512 * 1024)]).write(to: path)
            var direct = [Double](), cached = [Double]()
            for iteration in 0...samples {
                let snapshot = BridgeListenerSnapshot()
                for useCache in (iteration.isMultiple(of: 2) ? [false, true] : [true, false]) {
                    let start = DispatchTime.now().uptimeNanoseconds
                    for _ in 0..<200 {
                        let port = useCache ? await snapshot.port(path.path) : configuredPort(path.path)
                        check(port == 8766, "benchmark listener parity")
                    }
                    let elapsed = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000
                    if iteration > 0 {
                        if useCache { cached.append(elapsed) } else { direct.append(elapsed) }
                    }
                }
            }
            print("Listener 200 inspections: uncached median \(direct.sorted()[samples / 2]) ms; cached median \(cached.sorted()[samples / 2]) ms")
            print("Uncached samples \(direct); cached samples \(cached)")
        }
    }

    static func main() async throws {
        if CommandLine.arguments.dropFirst().first == "--listener-fixture" { listenFixture() }
        if CommandLine.arguments.dropFirst().first == "--bench-listener" { try await benchManager(false); return }
        if CommandLine.arguments.dropFirst().first == "--bench-events" { try await benchManager(true); return }
        try processOwnership()
        check(explicitBridgeConfiguration(["bridge", "--config", "/tmp/a config.json", "--port", "8766"]) ==
              URL(fileURLWithPath: "/tmp/a config.json").resolvingSymlinksInPath().path, "config identity with spaces and override")
        check(explicitBridgeConfiguration(["bridge", "--config=/tmp/example.json"]) != nil, "equals config argument")
        check(explicitBridgeConfiguration(["bridge", "--config", "relative.json"]) == nil, "ambiguous relative path")
        check(explicitBridgeConfiguration(["bridge", "--config", "/tmp/a", "--config", "/tmp/b"]) == nil, "ambiguous repeated config")
        let processList = "12345 /opt/bin/codex-free\n12346 /usr/bin/unrelated\n"
        let otherArgs: (pid_t) -> [String]? = { _ in ["codex-free", "--config", "/tmp/development.json", "--port", "3000"] }
        check(bridgeConfigurationActivity("/tmp/roblox.json", executables: [], processList: processList,
                                          arguments: otherArgs) == .stopped, "unrelated development bridge does not block Roblox permission review")
        check(bridgeConfigurationActivity("/tmp/development.json", executables: [], processList: processList,
                                          arguments: otherArgs) == .running, "same config blocks regardless of launch port")
        check(bridgeConfigurationActivity("/tmp/roblox.json", executables: [], processList: processList,
                                          arguments: { _ in nil }) == .uncertain, "unreadable bridge arguments remain blocked")
        check(bridgeProcessArguments(getpid())?.first != nil, "read real argv without environment")
        check(portArguments("") == [], "blank port uses profile")
        check(portArguments("3002") == ["--port", "3002"], "explicit port")
        check(portArguments("65535") == ["--port", "65535"], "upper bound")
        let profile = SavedBridgeProfile(name: "Roblox", project: "/game", configuration: "/private/game.json",
                                         executable: "/bin/bridge", port: "8766", capture: "")
        check(profile.valid, "valid saved profile")
        let profileData = try JSONEncoder().encode([profile])
        check(SavedBridgeProfile.decode(profileData) == [profile], "profile round trip")
        let duplicates = try JSONEncoder().encode([profile, profile])
        check(SavedBridgeProfile.decode(duplicates) == nil, "duplicate profile names rejected")
        let bad = SavedBridgeProfile(name: "Bad", project: "relative", configuration: "/config",
                                     executable: "/bin/bridge", port: "8766", capture: "")
        check(!bad.valid, "relative profile path rejected")
        check(SavedBridgeProfile.decode(Data(repeating: 0, count: 512 * 1024 + 1)) == nil, "profile data bounded")
        for invalid in ["0", "1023", "65536", "abc", " 3002", "+3002"] {
            check(portArguments(invalid) == nil, "invalid port \(invalid)")
        }
        check(BridgeEvent.parse("Tools loaded (51): 51 native + 0 upstream-facing MCP tools") == .toolCount(51), "tool count")
        check(BridgeEvent.parse("OpenAI Secure MCP Tunnel: ready") == .ready, "ready")
        check(BridgeEvent.parse("OpenAI Secure MCP Tunnel: restarted; readiness /readyz") == .ready, "restarted")
        check(BridgeEvent.parse("OpenAI Secure MCP Tunnel: restart attempt 1 in 2s") == .reconnecting, "reconnecting")
        check(BridgeEvent.parse("secret token") == nil, "ignore unrecognized data")
        let reader = EventReader()
        check(reader.feed(Data("OpenAI Secure MCP".utf8)).isEmpty, "partial line")
        check(reader.feed(Data(" Tunnel: ready\nsecret\n".utf8)) == [.ready], "split line")
        check(reader.feed(Data("\rTools loaded (3): ready\n\u{2028}OpenAI Secure MCP Tunnel: ready\n\r\nordinary\n".utf8)) == [.toolCount(3), .ready], "leading ASCII and Unicode newlines retained")
        check(reader.feed(Data((String(repeating: "x", count: 10000) + "\nTools loaded (2): ready\n").utf8)) == [.toolCount(2)], "bounded oversized line")
        let prefix = "Tools loaded (7): "
        let exact = prefix + String(repeating: "x", count: 4096 - prefix.utf8.count)
        check(reader.feed(Data(exact.utf8)).isEmpty, "line boundary waits for newline")
        check(reader.feed(Data("\n".utf8)) == [.toolCount(7)], "accept exact 4096-byte line")
        check(reader.feed(Data(exact.utf8)).isEmpty && reader.feed(Data("x".utf8)).isEmpty, "skip fragmented oversized line")
        let following = Data([10, 255, 10]) + Data("OpenAI Secure MCP Tunnel: ready\r\n".utf8)
        check(reader.feed(following) == [.ready], "recover after oversized and invalid UTF-8 lines")
        let integrations = """
        {"rows":[{"index":1,"enabled":true,"transport":"stdio","exposure":"gateway","allow_count":2,
                  "exclude_count":0,"startup_timeout":"default","tool_timeout":"configured","issue":null}],
         "total":1,"truncated":false,"issue":null}
        """
        check(MCPInventory.parse(integrations)?.rows.first?.allowCount == 2, "redacted integration inventory decoded")
        check(MCPInventory.parse(integrations)?.rows.first?.displayState == "Enabled", "valid integration shown as enabled")
        let localIntegrations = integrations.replacingOccurrences(of: "\"total\":1", with: "\"names\":[\"Example\"],\"total\":1")
        if let local = MCPInventory.parse(localIntegrations), let row = local.rows.first {
            check(local.localName(row) == "Example", "local inventory exposes editable name")
        } else { check(false, "local inventory decoded") }
        check(MCPInventory.parse(localIntegrations.replacingOccurrences(of: "[\"Example\"]", with: "[]")) == nil,
              "misaligned local names rejected")
        let invalidIntegration = integrations.replacingOccurrences(of: "\"issue\":null}],", with: "\"issue\":\"Invalid configuration\"}],")
        check(MCPInventory.parse(invalidIntegration)?.rows.first?.displayState == "Invalid", "invalid integration is not shown as enabled")
        let preset = integrations.replacingOccurrences(of: "\"index\":1", with: "\"index\":1,\"preset\":\"Roblox Studio\"")
        check(MCPInventory.parse(preset)?.rows.first?.preset == "Roblox Studio", "known preset decoded")
        check(MCPInventory.parse(preset.replacingOccurrences(of: "Roblox Studio", with: "untrusted label")) == nil,
              "arbitrary preset label rejected")
        check(MCPInventory.parse(integrations.replacingOccurrences(of: "gateway", with: "unsupported")) == nil,
              "unknown integration exposure rejected")
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("codexfree-test-" + UUID().uuidString, isDirectory: true)
        let paths = BridgePaths(root: root, home: root)
        defer { try? FileManager.default.removeItem(at: root) }
        try FileManager.default.createDirectory(at: paths.debugCache, withIntermediateDirectories: true)
        let revealRoot = root.resolvingSymlinksInPath()
        let revealConfig = revealRoot.appendingPathComponent("reveal.json")
        let revealKey = revealRoot.appendingPathComponent("fixture.key")
        let revealID = "tunnel_" + String(repeating: "a", count: 32)
        try Data("synthetic_key\n".utf8).write(to: revealKey)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: revealKey.path)
        try JSONSerialization.data(withJSONObject: ["openaiTunnel": ["tunnelId": revealID, "apiKeyRef": "file:" + revealKey.path]]).write(to: revealConfig)
        check(localConnectionKey(revealConfig.path, expectedTunnel: revealID) == "synthetic_key", "local reveal resolves private fixture")
        check(localConnectionKey(revealConfig.path, expectedTunnel: "other") == nil, "stale connection rejected")
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: revealKey.path)
        check(localConnectionKey(revealConfig.path, expectedTunnel: revealID) == nil, "insecure fixture rejected")
        let listenerConfig = root.appendingPathComponent("listener.json")
        let snapshot = BridgeListenerSnapshot()
        try Data("{\"port\":4101}".utf8).write(to: listenerConfig)
        let firstPort = await snapshot.port(listenerConfig.path)
        check(firstPort == 4101, "initial listener configuration")
        let originalDate = try FileManager.default.attributesOfItem(atPath: listenerConfig.path)[.modificationDate]!
        try Data("{\"port\":4102}".utf8).write(to: listenerConfig, options: .atomic)
        try FileManager.default.setAttributes([.modificationDate: originalDate], ofItemAtPath: listenerConfig.path)
        let replacementPort = await snapshot.port(listenerConfig.path)
        check(replacementPort == 4102, "same-size and same-mtime replacement refreshes port")
        try FileManager.default.removeItem(at: listenerConfig)
        let missingPort = await snapshot.port(listenerConfig.path)
        check(missingPort == nil, "disappearing listener configuration clears snapshot")
        try Data("[package]".utf8).write(to: paths.checkout.appendingPathComponent("Cargo.toml"))
        // /var on macOS is an alias for /private/var. Test with canonical root.
        let canonical = BridgePaths(root: root.resolvingSymlinksInPath(), home: root)
        check(canonical.cleanTargetIsSafe(), "safe target")
        try FileManager.default.removeItem(at: paths.debugCache)
        try FileManager.default.createSymbolicLink(at: paths.debugCache, withDestinationURL: paths.checkout)
        check(!canonical.cleanTargetIsSafe(), "symlink target rejected")
        let legacyRoot = root.appendingPathComponent("codex-free-transfer", isDirectory: true)
        let currentRoot = root.appendingPathComponent("codex-free-plus", isDirectory: true)
        let legacy = BridgePaths(root: legacyRoot, home: root)
        try FileManager.default.createDirectory(at: legacy.checkout, withIntermediateDirectories: true)
        try Data().write(to: legacy.checkout.appendingPathComponent("Cargo.toml"))
        try Data().write(to: legacy.configuration)
        check(BridgePaths.installed(in: root).root == legacyRoot, "legacy installation fallback")
        try FileManager.default.moveItem(at: legacyRoot, to: currentRoot)
        let relocated = BridgePaths.installed(in: root)
        check(relocated.root == currentRoot, "renamed installation discovery")
        check(relocated.restoreSavedPath(legacy.configuration.path) == relocated.configuration.path,
              "saved configuration path after rename")
        check(relocated.restoreSavedPath(legacy.binary.path) == legacy.binary.path, "missing replacement stays selectable")
        let unrelated = legacyRoot.path + "-backup/mac-settings.json"
        check(relocated.restoreSavedPath(unrelated) == unrelated, "legacy path prefix boundary")
        let oldCheckout = relocated.checkout
        let oldConfig = relocated.configuration
        try FileManager.default.removeItem(at: relocated.checkout)
        try Data().write(to: currentRoot.appendingPathComponent("Cargo.toml"))
        let direct = BridgePaths.installed(in: root)
        check(direct.checkout == currentRoot, "direct source checkout layout")
        let releasePaths = BridgePaths(root: direct.checkout.resolvingSymlinksInPath(), home: direct.home)
        let stagingRoot = releasePaths.checkout.appendingPathComponent("target/staged-release")
        let receipt = stagingRoot.appendingPathComponent("current")
        let staged = stagingRoot.appendingPathComponent("release.abcd1234/codex-free")
        let stagedHelper = staged.deletingLastPathComponent().appendingPathComponent("codex-free-nl-embed")
        check(releasePaths.stagedRelease == nil, "unbuilt staging path unavailable")
        try FileManager.default.createDirectory(at: staged.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data("release.abcd1234\n".utf8).write(to: receipt)
        for executable in [staged, stagedHelper] {
            try Data().write(to: executable)
            check(releasePaths.stagedRelease == nil, "both staged files must be executable")
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: executable.path)
        }
        check(releasePaths.stagedRelease?.path == staged.path, "select complete staged generation")
        try Data("release.wxyz9876\n".utf8).write(to: receipt)
        check(releasePaths.stagedRelease == nil && releasePaths.canLaunch(staged.path), "selected generation survives new receipt")
        try FileManager.default.removeItem(at: staged)
        try FileManager.default.createSymbolicLink(at: staged, withDestinationURL: URL(fileURLWithPath: "/usr/bin/true"))
        check(!releasePaths.canLaunch(staged.path), "launch rechecks the staged generation for symlinks")
        try FileManager.default.createDirectory(at: direct.binary.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data().write(to: direct.binary)
        let privateConfig = root.appendingPathComponent(".codex-free/plus-local/mac-settings.json")
        try FileManager.default.createDirectory(at: privateConfig.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.moveItem(at: oldConfig, to: privateConfig)
        check(direct.defaultConfig == privateConfig.path, "configuration outside source checkout")
        check(direct.restoreSavedPath(oldConfig.path) == privateConfig.path, "restore old settings path")
        check(direct.restoreSavedPath(oldCheckout.path) == currentRoot.path, "restore old checkout path")
        check(direct.restoreSavedPath(relocated.root.path + "/codex-free/target/release/codex-free") == direct.binary.path,
              "restore old binary path")
        check(paths.environment(base: ["PATH":"/usr/bin", "KEEP":"value"])["KEEP"] == "value", "preserve environment")
        check(paths.environment(base: ["PATH":"/usr/bin"])["PATH"]?.hasPrefix("/opt/homebrew/opt/python@3.13/libexec/bin:") == true, "Python path")
        let result = try runUtility("/usr/bin/printf", arguments: ["test"])
        check(result.status == 0 && result.text == "test", "utility process")
        let brew = """
        {"platform":"Darwin","profile":"build","manager":"brew","packages":["ripgrep"],"steps":[["/opt/homebrew/bin/brew","install","ripgrep"]],"blocked":null,"selected":null,"requested_commands":["rg"],"remaining_unmapped":[]}
        """
        let inventory = #"[{"command":"rg","availability":"Not found","permission":"Not verified"},{"command":"git","availability":"Found on PATH","permission":"Allowed"}]"#
        check(CommandInventoryRow.parse(inventory)?.map(\.command) == ["rg", "git"], "structured command inventory")
        for availability in ["Found on PATH", "Not found", "Unverified alias"] {
            for permission in ["Allowed", "Not granted", "Not verified"] {
                let row = CommandInventoryRow(command: "git", availability: availability, permission: permission)
                let expected: CommandInventoryStatus = availability == "Not found" ? .missing :
                    (availability == "Found on PATH" && permission == "Allowed" ? .ready : .attention)
                check(row.status == expected, "inventory status \(availability) / \(permission)")
            }
        }
        let reviewed = BrewProvisionPlan.parse(brew)
        let targeted = brew.replacingOccurrences(of: "\"selected\":null", with: "\"selected\":[\"rg\"]")
        check(BrewProvisionPlan.parse(targeted)?.installStep == ["/opt/homebrew/bin/brew","install","ripgrep"], "targeted package plan accepted")
        check(BrewProvisionPlan.parse(targeted.replacingOccurrences(of: "\"selected\":[\"rg\"]", with: "\"selected\":[\"git\"]"))?.installStep == nil, "inconsistent targeted plan rejected")
        check(CommandReviewSnapshot.parse("{\"rows\":" + inventory + ",\"plan\":" + targeted + "}")?.plan.selected == ["rg"], "combined review snapshot")
        check(CommandReviewSnapshot.parse("{\"rows\":" + inventory.replacingOccurrences(of: "git", with: "rg") + ",\"plan\":" + targeted + "}") == nil, "combined duplicate rows rejected")
        check(commandInstallBlocker(plan: reviewed, busy: false, running: false) == nil, "reviewed install enabled")
        check(commandInstallBlocker(plan: reviewed, busy: false, running: true) == nil, "running bridge permits reviewed package-only install")
        check(commandInstallBlocker(plan: reviewed, busy: true, running: false) != nil, "busy manager prevents install")
        check(commandInstallBlocker(plan: nil, busy: false, running: false) != nil, "unreviewed install disabled")
        check(commandBulkInstallBlocker(busy: false, running: false) == nil, "bulk review available without prior plan")
        check(commandBulkInstallBlocker(busy: false, running: true) == nil, "bulk package review available while running")
        check(commandBulkInstallBlocker(busy: true, running: false) != nil, "bulk install blocked while busy")
        check(commandInstallBlocker(plan: BrewProvisionPlan.parse(brew.replacingOccurrences(of: "ripgrep", with: "--force")), busy: false, running: false) != nil, "unsafe plan disabled")
        check(CommandInventoryRow.parse(inventory.replacingOccurrences(of: "git", with: "rg")) == nil, "duplicate inventory rows rejected")
        check(CommandInventoryRow.parse(inventory.replacingOccurrences(of: "Not found", with: "Unknown")) == nil, "unknown inventory status rejected")
        check(BrewProvisionPlan.parse(brew)?.installStep == ["/opt/homebrew/bin/brew","install","ripgrep"], "fixed brew install plan")
        check(BrewProvisionPlan.parse(brew.replacingOccurrences(of: "\"install\"", with: "\"upgrade\""))?.installStep == nil, "reject unexpected operation")
        check(BrewProvisionPlan.parse(brew.replacingOccurrences(of: "ripgrep", with: "--force"))?.installStep == nil, "reject package options")
        check(BrewProvisionPlan.parse(brew.replacingOccurrences(of: "/opt/homebrew/bin/brew", with: "brew"))?.installStep == nil, "reject relative executable")
        check(diskKiB(root) != nil, "storage query")
        var tuning = BridgeTuning()
        check(tuning.arguments().isEmpty, "override disabled by default")
        tuning.enabled = true
        tuning.preset("lightweight")
        let arguments = tuning.arguments()
        check(arguments.count == 2 && arguments[0] == "--performance-overrides", "typed override arguments")
        let json = try JSONSerialization.jsonObject(with: Data(arguments[1].utf8)) as! [String: Any]
        check(json["scanSlots"] as? Int == 4 && json["literalIndexFiles"] as? Int == 512, "lightweight preset")
        check(json["deferCatalogStartup"] == nil, "inherits catalogue startup from configuration by default")
        tuning.deferCatalogStartup = true
        let deferred = try JSONSerialization.jsonObject(with: Data(tuning.arguments()[1].utf8)) as! [String: Any]
        check(deferred["deferCatalogStartup"] as? Bool == true, "serializes on-demand catalogue startup")
        tuning.deferCatalogStartup = false
        let eager = try JSONSerialization.jsonObject(with: Data(tuning.arguments()[1].utf8)) as! [String: Any]
        check(eager["deferCatalogStartup"] as? Bool == false, "explicit eager startup overrides configuration")
        tuning.preset("heavy")
        check(tuning.scanSlots == 10 && tuning.maxToolOutputTokens == 65536, "heavy preset")
        let report = BridgeReport.parse("""
        warning
        {"valid":true,"version":"1.9.1","platform":"darwin","arch":"arm64","nativeTools":51,"port":3000,"tunnelConfigured":true,"bearerConfigured":false,"executionMode":"allowlist","allowedCommands":383,"profile":"heavy","scanSlots":8,"batchJobs":6,"readJobs":8,"literalIndexFiles":4096,"repositoryIndexMib":128,"adaptiveWorkers":true,"maxToolOutputTokens":65536}
        """)
        check(report?.safeToLaunch == true && report?.nativeTools == 51, "validated diagnostics")
        check(BridgeReport.parse("invalid response") == nil, "invalid diagnostics")
        let health = MemoryHealth.parse("""
        {"transcripts_enabled":true,"persistent_memory_enabled":true,"recall_allowed":true,"archive":{"directory":"/tmp/archive","exists":true},"transcript_records":4,"conversations":2,"browser_records":3,"browser_conversations":1,"host_completeness_verified":false}
        """)
        check(health?.browserRecords == 3 && health?.recallAllowed == true, "memory health report")
        check(health?.working == nil && health?.archiveRecallAllowed == nil, "legacy memory report remains compatible")
        let archiveOnly = """
        {"transcripts_enabled":false,"persistent_memory_enabled":true,"recall_allowed":false,"archive_recall_allowed":true,"archive":{"directory":"/tmp/archive","exists":true},"database_bytes":57344,"working":{"quota_bytes":16384,"payload_bytes":8192,"recoverable_notes":11,"has_plan":false,"has_handoff":true},"host_completeness_verified":false}
        """
        let separate = MemoryHealth.parse(archiveOnly)
        check(separate?.archiveRecallAllowed == true && separate?.recallAllowed == false, "independent archive policy")
        check(separate?.working?.payloadBytes == 8192 && separate?.working?.hasHandoff == true, "working state metadata")
        check(MemoryHealth.parse(archiveOnly.replacingOccurrences(of: "8192", with: "-1")) == nil, "reject negative working size")
        check(MemoryHealth.parse("invalid") == nil, "invalid memory report")
        let probe = """
        {"local_only":true,"project_memory_sent":false,"project_memory_in_preview":true,"context_bytes":8192,"encoded_input_bytes":1200,"omitted_prior_turns":0,"compacted_prior_turns":0}
        """
        check(RecallProbeReport.parse(probe,budget:8192)?.projectMemoryInPreview == true, "valid local recall check")
        check(RecallProbeReport.parse(probe,budget:4096) == nil, "reject mismatched context budget")
        check(RecallProbeReport.parse(probe.replacingOccurrences(of: "1200", with: "9000"),budget:8192) == nil, "reject oversized report")
        let sources = """
        {"local_only":true,"project_memory_sent":false,"project_memory_in_preview":true,"context_bytes":8192,"encoded_input_bytes":1200,"omitted_prior_turns":0,"compacted_prior_turns":0,"evidence_scope":"transcript","evidence_counts":{"task_matches":0,"history_matches":0,"transcript_matches":2,"archive_notes":0}}
        """
        check(RecallProbeReport.parse(sources,budget:8192)?.evidenceCounts?.transcriptMatches == 2, "metadata source breakdown")
        let degraded = sources.replacingOccurrences(of: "\"evidence_scope\":\"transcript\"", with: "\"evidence_scope\":\"transcript\",\"stem_status\":\"unavailable\"")
        check(RecallProbeReport.parse(degraded,budget:8192)?.stemStatus == "unavailable", "degraded word index status")
        check(RecallProbeReport.parse(degraded.replacingOccurrences(of: "\"stem_status\":\"unavailable\"", with: "\"stem_status\":\"unknown\""),budget:8192) == nil, "reject unknown word index status")
        check(RecallProbeReport.parse(degraded.replacingOccurrences(of: "\"project_memory_in_preview\":true", with: "\"project_memory_in_preview\":false"),budget:8192) == nil, "reject word index status without evidence")
        let fallback = sources.replacingOccurrences(of: "\"archive_notes\":0", with: "\"archive_notes\":0,\"terminology_matches\":1")
        check(RecallProbeReport.parse(fallback,budget:8192)?.evidenceCounts?.terminologyMatches == 1, "terminology subset reported")
        check(RecallProbeReport.parse(fallback.replacingOccurrences(of: "\"terminology_matches\":1", with: "\"terminology_matches\":3"),budget:8192) == nil, "reject impossible terminology subset")
        let semanticFallback = fallback.replacingOccurrences(of: "\"terminology_matches\":1", with: "\"terminology_matches\":0,\"semantic_matches\":2")
        check(RecallProbeReport.parse(semanticFallback,budget:8192)?.evidenceCounts?.semanticMatches == 2, "semantic subset reported")
        check(RecallProbeReport.parse(semanticFallback.replacingOccurrences(of: "\"semantic_matches\":2", with: "\"semantic_matches\":3"),budget:8192) == nil, "reject impossible semantic subset")
        let partial = semanticFallback.replacingOccurrences(of: "\"evidence_scope\":\"transcript\"", with: "\"evidence_scope\":\"transcript\",\"semantic_scan_scope\":\"recent_and_lexical_candidates\",\"semantic_older_candidate_chunks\":32")
        check(RecallProbeReport.parse(partial,budget:8192)?.semanticOlderCandidateChunks == 32, "partial old-candidate metadata")
        check(RecallProbeReport.parse(partial.replacingOccurrences(of: "\"semantic_older_candidate_chunks\":32", with: "\"semantic_older_candidate_chunks\":1025"),budget:8192) == nil, "reject excessive old-candidate count")
        check(RecallProbeReport.parse(partial.replacingOccurrences(of: "recent_and_lexical_candidates", with: "unknown"),budget:8192) == nil, "reject unknown semantic scope")
        check(TranscriptAccess.configured.semanticArguments.isEmpty, "default semantic probe uses configuration")
        check(TranscriptAccess.enabled.semanticArguments == ["--automatic-semantic-recall", "true"], "explicit local semantic opt-in")
        check(RecallProbeReport.parse(sources.replacingOccurrences(of: "\"transcript_matches\":2", with: "\"transcript_matches\":-1"),budget:8192) == nil, "reject invalid count")
        check(TranscriptAccess.configured.arguments.isEmpty, "default does not change privacy policy")
        check(TranscriptAccess.enabled.arguments == ["--transcript-access", "true"], "explicit opt-in")
        check(TranscriptAccess.disabled.arguments == ["--transcript-access", "false"], "explicit opt-out")
        print("PASS: native manager core checks")
    }
}
