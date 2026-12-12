import SwiftUI
import AppKit
import Foundation

@MainActor
final class BridgeController: ObservableObject {
    static let shared = BridgeController()
    let paths = BridgePaths.installed
    @Published var project: String { didSet { if project != oldValue { settingsMessage = "Workspace preferences changed."; transcriptAccess = .configured; invalidateMemory() } } }
    @Published var configuration: String {
        didSet {
            guard configuration != oldValue else { return }
            settingsMessage = "Workspace preferences changed."
            transcriptAccess = .configured
            invalidateMemory()
            resetCommandReview()
            mcpInventory = nil; mcpConfigurationGeneration = UUID()
            mcpStatus = "Inspect the selected configuration on demand."
            mcpEditorName = ""; mcpEditorNames = []; mcpEditorFields = [:]; mcpEditorRevision = nil
            mcpEditorStatus = "Configuration changed. Load an entry from this profile."
            tunnelID = ""; tunnelKey = ""; tunnelReference = ""; tunnelRevision = nil
            tunnelRemoveLegacy = false
            tunnelStatus = "Configuration changed. Load its tunnel settings."
        }
    }
    @Published var executable: String { didSet { if executable != oldValue { settingsMessage = "Workspace preferences changed."; transcriptAccess = .configured; invalidateMemory() } } }
    @Published var captureConfiguration: String { didSet { if captureConfiguration != oldValue { invalidateMemory() } } }
    @Published private(set) var savedProfiles = [SavedBridgeProfile]()
    @Published private(set) var selectedProfile: String?
    @Published var profileName = ""
    private var profileStoreReadable = true
    @Published var tuning: BridgeTuning {
        didSet {
            if tuning != oldValue, let data = try? JSONEncoder().encode(tuning) {
                UserDefaults.standard.set(data, forKey: "plusPerformanceSettings")
            }
        }
    }
    @Published private(set) var report: BridgeReport?
    @Published private(set) var diagnosticMessage = "Validate to inspect effective settings."
    @Published private(set) var settingsMessage = "Save selected paths without starting the bridge."
    @Published private(set) var commandReview = ""
    @Published private(set) var commandReviewBusy = false
    @Published private(set) var commandInventory = [CommandInventoryRow]()
    @Published private(set) var commandPlan: BrewProvisionPlan?
    @Published var commandTarget = "" { didSet { if oldValue != commandTarget { resetCommandReview() } } }
    @Published var commandCategory = "all" { didSet { if oldValue != commandCategory { resetCommandReview() } } }
    @Published var commandCopySource = "" { didSet { if oldValue != commandCopySource { resetCommandReview() } } }
    @Published var selectedCommands = Set<String>()
    private var commandReviewGeneration = UUID()
    var commandConfiguration: String { commandTarget.isEmpty ? configuration : commandTarget }
    private func resetCommandReview() {
        commandReviewGeneration = UUID()
        commandReview = ""; commandInventory = []; commandPlan = nil
        selectedCommands.removeAll()
    }
    var commandConnectionOptions: [(path: String, label: String)] {
        var result: [(String, String)] = [(configuration, "Current: " + (selectedProfile ?? URL(fileURLWithPath: configuration).lastPathComponent))]
        var seen: Set<String> = [configuration]
        for entry in localConnections where entry.readable {
            if seen.insert(entry.path).inserted {
                result.append((entry.path, connectionLabel(entry)))
            }
        }
        for profile in savedProfiles {
            let path = paths.restoreSavedPath(profile.configuration)
            if seen.insert(path).inserted { result.append((path, profile.name)) }
        }
        if !commandTarget.isEmpty, seen.insert(commandTarget).inserted {
            result.append((commandTarget, URL(fileURLWithPath: commandTarget).lastPathComponent))
        }
        return result
    }
    func chooseCommandConfiguration() {
        guard !commandReviewBusy, !maintenanceBusy else { return }
        let picker = NSOpenPanel()
        picker.canChooseFiles = true; picker.canChooseDirectories = false
        picker.allowsMultipleSelection = false
        picker.directoryURL = paths.home.appendingPathComponent(".codex-free")
        if picker.runModal() == .OK, let url = picker.url { commandTarget = url.path }
    }
    var commandPermissionBlocker: String? {
        if commandReviewBusy || maintenanceBusy || pendingStart != nil || startingAll {
            return "Finish the current operation first."
        }
        let target = commandConfiguration
        if runs.slots.contains(where: { runs[$0]?.selection.configuration == target }) {
            return "Stop the target server before changing its command permissions."
        }
        return nil
    }
    private func commandTargetHasListener(_ target: String) -> Bool {
        let binaries = [executable] + savedProfiles.map { paths.restoreSavedPath($0.executable) }
        return externalBridgeConfigurationActivity(target, executables: binaries) != .stopped
    }
    private struct CommandPermissionResponse: Decodable {
        var revision: String?
        var commands: [String]?
        var saved: Bool?
        var error: String?
    }
    func approveSelectedCommands() {
        if let blocker = commandPermissionBlocker { commandReview = blocker; return }
        let selected = commandConfiguration, generation = commandReviewGeneration
        let names = commandInventory.filter { $0.canGrant && selectedCommands.contains($0.command) }.map(\.command)
        guard !names.isEmpty, names.count <= 64,
              selected.hasPrefix("/"),
              let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else {
            commandReview = "Review and select installed commands first (up to 64)."
            return
        }
        guard !commandTargetHasListener(selected) else {
            commandReview = "The target server is running or another bridge's configuration cannot be verified. Stop the relevant bridge and review again."
            return
        }
        let env = paths.environment(base: ProcessInfo.processInfo.environment), home = paths.home
        let args = ["python3", "-I", "-B", helper.path, "--config", selected, "--permission-editor"]
        guard let request = try? JSONSerialization.data(withJSONObject: ["action": "review", "commands": names]) else { return }
        commandReviewBusy = true
        Task {
            let result = await Task.detached(priority: .utility) {
                guard let run = try? runUtility("/usr/bin/env", arguments: args, cwd: home, environment: env, input: request),
                      run.status == 0 else { return nil as CommandPermissionResponse? }
                return try? JSONDecoder().decode(CommandPermissionResponse.self, from: Data(run.text.utf8))
            }.value
            defer { commandReviewBusy = false }
            guard commandConfiguration == selected, generation == commandReviewGeneration else { return }
            guard let revision = result?.revision, let reviewed = result?.commands,
                  Set(reviewed) == Set(names), reviewed.count == names.count else {
                commandReview = "Permission review changed or failed. Refresh the inventory and select again."
                return
            }
            let alert = NSAlert()
            alert.messageText = "Approve selected command permissions?"
            alert.informativeText = "Target: " + selected + "\n\n" + reviewed.joined(separator: ", ") +
                "\n\nConfirm that this server is stopped, including independently launched instances. Only these names will be added. Other settings stay unchanged and an original backup is retained."
            alert.addButton(withTitle: "Approve")
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn,
                  commandConfiguration == selected, generation == commandReviewGeneration,
                  !maintenanceBusy, pendingStart == nil, !startingAll,
                  !runs.slots.contains(where: { runs[$0]?.selection.configuration == selected }),
                  !commandTargetHasListener(selected),
                  let payload = try? JSONSerialization.data(withJSONObject: ["action": "apply", "commands": reviewed, "revision": revision]) else {
                commandReview = "No permissions changed."
                return
            }
            let saved = await Task.detached(priority: .utility) {
                guard let run = try? runUtility("/usr/bin/env", arguments: args, cwd: home, environment: env, input: payload),
                      run.status == 0,
                      let result = try? JSONDecoder().decode(CommandPermissionResponse.self, from: Data(run.text.utf8)) else { return false }
                return result.saved == true && result.commands == reviewed
            }.value
            resetCommandReview()
            commandReview = saved ? "Approved \(reviewed.count) commands for the selected configuration. Backup retained. Start the target server when ready." :
                "Permission update was not confirmed. Review the target configuration before retrying."
        }
    }
    @Published private(set) var mcpInventory: MCPInventory?
    @Published private(set) var mcpStatus = "Inspect the selected configuration on demand."
    @Published private(set) var mcpInspection: UUID?
    @Published var mcpEditorName = ""
    @Published var mcpEditorFields: [String: String] = [:]
    @Published private(set) var mcpEditorNames: [String] = []
    @Published private(set) var mcpEditorStatus = "Enter a new name or list existing entries, then load the form."
    private var mcpEditorRevision: String?
    private var mcpEditorLoadedName = ""
    private var mcpEditorLoadedConfig = ""
    private struct MCPFormResponse: Decodable {
        var names: [String]?
        var total: Int?
        var fields: [String: String]?
        var revision: String?
        var exists: Bool?
        var protected: Bool?
        var saved: Bool?
        var unchanged: Bool?
        var error: String?
        var inventory: MCPInventory?
    }
    private var mcpConfigurationGeneration = UUID()
    @Published var tunnelID = ""
    @Published var tunnelKey = ""
    @Published var tunnelReference = ""
    @Published var tunnelRemoveLegacy = false
    @Published private(set) var tunnelStatus = "Load the selected configuration before setup."
    private var tunnelRevision: String?
    struct LocalConnection: Decodable, Identifiable, Equatable {
        let path: String
        let tunnel: String
        let credential: Bool
        let integrations: [String]
        let total: Int
        let readable: Bool
        var id: String { path }
        var integrationSummary: String {
            let summary = integrations.isEmpty ? "No explicit MCP integrations" : integrations.joined(separator: ", ")
            let more = total > integrations.count ? " (+\(total - integrations.count) more)" : ""
            return summary + more
        }
    }
    @Published private(set) var localConnections = [LocalConnection]()
    @Published private(set) var connectionsBusy = false
    @Published private(set) var connectionsStatus = "Inspect local configuration files to discover connections."
    @Published private(set) var active = false
    @Published private(set) var externalListener = false
    @Published var developmentPort = UserDefaults.standard.string(forKey: "plusDevelopmentPort") ?? "" {
        didSet { if selectedProfile == nil, developmentPort != oldValue, portArguments(developmentPort) != nil { UserDefaults.standard.set(developmentPort, forKey: "plusDevelopmentPort") } }
    }
    @Published private(set) var status = "Stopped"
    @Published private(set) var toolCount: Int?
    @Published private(set) var events = [String]()
    @Published private(set) var totalKiB: Int64?
    @Published private(set) var debugKiB: Int64?
    @Published private(set) var maintenanceBusy = false
    @Published private(set) var maintenanceMessage = ""
    @Published private(set) var memoryHealth: MemoryHealth?
    @Published private(set) var captureMemoryHealth: MemoryHealth?
    @Published private(set) var memoryStatus = "Inspect the selected configuration on demand."
    @Published private(set) var memoryBusy = false
    @Published var probeQuery = "" { didSet { if oldValue != probeQuery { probeReport = nil } } }
    @Published var probeBudget = 8192 { didSet { if oldValue != probeBudget { probeReport = nil } } }
    @Published var probeSemanticAccess: TranscriptAccess = .configured { didSet { if oldValue != probeSemanticAccess { probeReport = nil } } }
    @Published private(set) var probeReport: RecallProbeReport?
    @Published private(set) var probeBusy = false
    @Published private(set) var probeStatus = "Run a local retrieval check."
    @Published private(set) var stagedCandidate: URL?
    @Published var transcriptAccess: TranscriptAccess = .configured {
        didSet { if transcriptAccess != oldValue { invalidateMemory() } }
    }
    private var runs = BridgeProcessRegistry()
    @Published private var profileStates = [BridgeProfileSlot: String]()
    private var profileLogs = [BridgeProfileSlot: [String]]()
    @Published private(set) var pendingStart: UUID?
    @Published private(set) var startingAll = false
    private var startSequence: UUID?
    private var onAllStopped: (() -> Void)?
    private var workspaceSelection: BridgeSelection?
    private var slot: BridgeProfileSlot { selectedProfile.map(BridgeProfileSlot.saved) ?? .workspace }
    private var selection: BridgeSelection {
        BridgeSelection(project: project, configuration: configuration, executable: executable,
                        port: developmentPort, capture: captureConfiguration)
    }
    private let listenerSnapshot = BridgeListenerSnapshot()

    var runningCount: Int { runs.count }
    func profileRunning(_ profile: SavedBridgeProfile) -> Bool { runs[.saved(profile.name)] != nil }
    func profileStatus(_ profile: SavedBridgeProfile) -> String { profileStates[.saved(profile.name)] ?? "Stopped" }

    func monitorExternalListeners() async {
        while !Task.isCancelled {
            let selected = configuration
            let devPort = developmentPort
            let checkDevelopment = !active
            let snapshot = listenerSnapshot
            let occupied = await Task.detached(priority: .utility) {
                guard checkDevelopment else { return false }
                if let port = parsedPortOverride(devPort) { return portOccupied(port) }
                return await portOccupied(snapshot.port(selected))
            }.value
            if Task.isCancelled { return }
            if !active && selected == configuration && devPort == developmentPort && externalListener != occupied {
                externalListener = occupied
            }
            try? await Task.sleep(nanoseconds: 2_500_000_000)
        }
    }

    init() {
        let defaults = UserDefaults.standard
        project = defaults.string(forKey: "projectPath").map(paths.restoreSavedPath) ?? paths.defaultProject
        let selectedConfiguration = defaults.string(forKey: "configurationPath").map(paths.restoreSavedPath) ?? paths.defaultConfig
        configuration = selectedConfiguration
        executable = defaults.string(forKey: "executablePath").map(paths.restoreSavedPath) ?? paths.defaultExecutable
        let captureCandidate = URL(fileURLWithPath: selectedConfiguration).deletingLastPathComponent()
            .appendingPathComponent("chatgpt-capture-settings.json").path
        captureConfiguration = defaults.string(forKey: "captureConfigurationPath").map(paths.restoreSavedPath)
            ?? (FileManager.default.isReadableFile(atPath: captureCandidate) ? captureCandidate : "")
        tuning = defaults.data(forKey: "plusPerformanceSettings")
            .flatMap { try? JSONDecoder().decode(BridgeTuning.self, from: $0) } ?? BridgeTuning()
        stagedCandidate = paths.stagedRelease
        if let data = defaults.data(forKey: "plusSavedBridgeProfiles") {
            if let decoded = SavedBridgeProfile.decode(data) { savedProfiles = decoded }
            else { profileStoreReadable = false }
        }
    }

    var profileBusy: Bool {
        pendingStart != nil || startingAll || maintenanceBusy || commandReviewBusy || memoryBusy || probeBusy || runs[slot]?.restart == true
    }

    func saveProfile() {
        guard !active, !profileBusy, profileStoreReadable else {
            settingsMessage = "Profiles unavailable while busy or stored profiles are invalid."
            return
        }
        let value = SavedBridgeProfile(name: profileName.trimmingCharacters(in: .whitespacesAndNewlines),
            project: project, configuration: configuration, executable: executable,
            port: developmentPort, capture: captureConfiguration)
        guard value.valid else { settingsMessage = "Use a name, absolute paths and a valid port."; return }
        guard !profileRunning(value) else { settingsMessage = "Stop that profile before replacing it."; return }
        guard FileManager.default.isReadableFile(atPath: value.configuration) else {
            settingsMessage = "Select an existing configuration; no credentials are copied."
            return
        }
        var next = savedProfiles
        if let index = next.firstIndex(where: { $0.name == value.name }) { next[index] = value }
        else if next.count < 16 { next.append(value) }
        else { settingsMessage = "Profile limit reached (16)."; return }
        guard storeProfiles(next) else { return }
        if selectedProfile == nil { workspaceSelection = selection }
        selectedProfile = value.name
        profileName = value.name
        settingsMessage = "Profile saved. The server configuration is unchanged."
    }

    private func storeProfiles(_ next: [SavedBridgeProfile]) -> Bool {
        guard let data = try? JSONEncoder().encode(next), SavedBridgeProfile.decode(data) != nil else {
            settingsMessage = "Profiles could not be saved within the storage limit."
            return false
        }
        UserDefaults.standard.set(data, forKey: "plusSavedBridgeProfiles")
        savedProfiles = next
        return true
    }

    func loadProfile(_ value: SavedBridgeProfile) {
        guard !profileBusy, value.valid else { return }
        selectProfile(value)
    }

    private func selectProfile(_ value: SavedBridgeProfile) {
        if selectedProfile == nil { workspaceSelection = selection }
        selectedProfile = value.name
        let saved = BridgeSelection(project: paths.restoreSavedPath(value.project),
            configuration: paths.restoreSavedPath(value.configuration), executable: paths.restoreSavedPath(value.executable),
            port: value.port, capture: value.capture.isEmpty ? "" : paths.restoreSavedPath(value.capture))
        select(runs[slot]?.selection ?? saved)
    }

    func loadWorkspace() {
        guard !profileBusy, selectedProfile != nil, let saved = workspaceSelection else { return }
        selectedProfile = nil
        select(runs[slot]?.selection ?? saved)
    }

    private func select(_ value: BridgeSelection) {
        project = value.project
        configuration = value.configuration
        executable = value.executable
        captureConfiguration = value.capture
        developmentPort = value.port
        profileName = selectedProfile ?? ""
        report = nil
        resetCommandReview()
        externalListener = false
        syncSelectedRun()
        diagnosticMessage = active ? "Selected a running managed server." : "Profile changed; validate before starting."
        invalidateMemory()
        settingsMessage = active ? "Running profile selected." : "Profile loaded. Validate or start when ready."
    }

    func removeProfile(_ value: SavedBridgeProfile) {
        guard !profileBusy, !profileRunning(value), profileStoreReadable else { return }
        guard storeProfiles(savedProfiles.filter { $0.name != value.name }) else { return }
        profileStates[.saved(value.name)] = nil
        profileLogs[.saved(value.name)] = nil
        if selectedProfile == value.name { loadWorkspace() }
        if profileName == value.name { profileName = "" }
        settingsMessage = "Profile removed. Configuration and project files retained."
    }

    func copyProfileStart(_ value: SavedBridgeProfile) {
        guard value.valid, let ports = portArguments(value.port) else { return }
        let arguments = [value.executable, "--work-dir", value.project, "--config", value.configuration,
                         "--require-authentication"] + ports
        let command = arguments.map { "'" + $0.replacingOccurrences(of: "'", with: "'\\''") + "'" }.joined(separator: " ")
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(command, forType: .string)
        settingsMessage = "Start command copied. Uses the saved configuration and port."
    }

    private func addEvent(_ message: String) {
        events.append(Date().formatted(date: .omitted, time: .standard) + "  " + message)
        if events.count > 100 { events.removeFirst(events.count - 100) }
        if runs[slot] == nil { profileLogs[slot] = events }
    }

    private func syncSelectedRun() {
        let run = runs[slot]
        let nextStatus = run?.status ?? profileStates[slot] ?? "Stopped"
        let nextEvents = run?.events ?? profileLogs[slot] ?? []
        if active != (run != nil) { active = run != nil }
        if status != nextStatus { status = nextStatus }
        if toolCount != run?.toolCount { toolCount = run?.toolCount }
        if events != nextEvents { events = nextEvents }
    }

    private func record(_ message: String, run: OwnedBridgeRun, at target: BridgeProfileSlot) {
        run.events.append(Date().formatted(date: .omitted, time: .standard) + "  " + message)
        if run.events.count > 100 { run.events.removeFirst(run.events.count - 100) }
        if runs[target] == nil { profileLogs[target] = run.events }
        if profileStates[target] != run.status { profileStates[target] = run.status }
        if target == slot { syncSelectedRun() }
    }

    func choose(_ target: ReferenceWritableKeyPath<BridgeController, String>, directory: Bool) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = directory
        panel.canChooseFiles = !directory
        panel.allowsMultipleSelection = false
        if panel.runModal() == .OK, let url = panel.url { self[keyPath: target] = url.path }
    }

    private func persistPaths(executable binary: String) {
        // Named profiles have their own storage; selecting or starting one
        // must not replace the default workspace on the next app launch.
        guard selectedProfile == nil else { return }
        let defaults = UserDefaults.standard
        defaults.set(project, forKey: "projectPath")
        defaults.set(configuration, forKey: "configurationPath")
        defaults.set(binary, forKey: "executablePath")
        defaults.set(captureConfiguration, forKey: "captureConfigurationPath")
        settingsMessage = "Workspace preferences saved for the next launch."
    }

    func saveSettings() {
        guard !active, !maintenanceBusy else { return }
        if let name = selectedProfile {
            profileName = name
            saveProfile()
            return
        }
        guard [project, configuration, executable].allSatisfy({ $0.hasPrefix("/") && !$0.contains("\0") }) else {
            settingsMessage = "Enter absolute paths before saving."
            return
        }
        persistPaths(executable: executable)
    }

    private var workspaceConfig: String { selectedProfile == nil ? configuration : workspaceSelection?.configuration ?? configuration }

    func connectionLabel(_ entry: LocalConnection) -> String {
        let names = savedProfiles.filter { $0.configuration == entry.path }.map(\.name)
        if !names.isEmpty { return names.joined(separator: ", ") }
        if let first = entry.integrations.first { return first.replacingOccurrences(of: "_", with: " ") }
        if entry.path == workspaceConfig { return "Codex-Free-Plus" }
        let stem = URL(fileURLWithPath: entry.path).deletingPathExtension().lastPathComponent
        if ["codex", "codex.config", "config", "mac-settings"].contains(stem.lowercased()) { return "Codex-Free-Plus" }
        return stem.replacingOccurrences(of: "[._-]config$", with: "", options: [.regularExpression, .caseInsensitive])
    }

    func isWorkspaceConnection(_ entry: LocalConnection) -> Bool { entry.path == workspaceConfig }

    func revealConnectionKey(_ entry: LocalConnection) {
        let confirm = NSAlert()
        confirm.messageText = "Reveal runtime API key?"
        confirm.informativeText = "The key for \(connectionLabel(entry)) will be visible in a local dialog until you close it. Do not share or capture it."
        confirm.addButton(withTitle: "Reveal")
        confirm.addButton(withTitle: "Cancel")
        guard confirm.runModal() == .alertFirstButtonReturn else { return }
        Task {
            let key = await Task.detached(priority: .utility) {
                localConnectionKey(entry.path, expectedTunnel: entry.tunnel)
            }.value
            let alert = NSAlert()
            alert.messageText = connectionLabel(entry)
            if let key {
                alert.informativeText = "Runtime API key (local only)"
                let field = NSTextField(string: key)
                field.isEditable = false
                field.isSelectable = true
                field.font = .monospacedSystemFont(ofSize: 12, weight: .regular)
                field.frame = NSRect(x: 0, y: 0, width: 440, height: 26)
                alert.accessoryView = field
                alert.addButton(withTitle: "Hide key")
                _ = alert.runModal()
                field.stringValue = ""
                alert.accessoryView = nil
            } else {
                alert.informativeText = "The credential is unavailable to this application, has changed, or is not in a private local file. Refresh the connection or use its original credential source."
                alert.addButton(withTitle: "Close")
                _ = alert.runModal()
            }
        }
    }

    private struct ConnectionInspection: Decodable {
        let connections: [LocalConnection]
        let inventory: MCPInventory?
    }

    func refreshConnections(inspectSelected: Bool = false) {
        guard !connectionsBusy,
              let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else { return }
        let candidates = [workspaceConfig, configuration] + savedProfiles.map(\.configuration)
        let inputs = candidates.filter { $0.hasPrefix("/") }
        guard !inputs.isEmpty else { return }
        let env = paths.environment(base: ProcessInfo.processInfo.environment), home = paths.home
        let selected = configuration, generation = mcpConfigurationGeneration
        let combined = inspectSelected && mcpInspection == nil && inputs.contains(selected)
        let request = UUID()
        if combined {
            mcpInspection = request
            mcpStatus = "Inspecting selected profile…"
        }
        connectionsBusy = true
        connectionsStatus = "Inspecting local configuration files…"
        Task {
            let report = await Task.detached(priority: .utility) {
                let options = combined ? ["--inspect-selected", selected] : []
                guard let result = try? runUtility("/usr/bin/env", arguments: ["python3", "-I", "-B", helper.path,
                    "--connection-inventory"] + inputs + options, cwd: home, environment: env, retainedOutputLimit: 65_536),
                      result.status == 0 else { return nil as ConnectionInspection? }
                let decoder = JSONDecoder()
                decoder.keyDecodingStrategy = .convertFromSnakeCase
                let data = Data(result.text.utf8)
                if combined { return try? decoder.decode(ConnectionInspection.self, from: data) }
                return (try? decoder.decode([LocalConnection].self, from: data)).map {
                    ConnectionInspection(connections: $0, inventory: nil)
                }
            }.value
            connectionsBusy = false
            if combined, mcpInspection == request {
                mcpInspection = nil
                if mcpConfigurationGeneration == generation {
                    if let inventory = report?.inventory, inventory.isValid {
                        displayMCPInventory(inventory)
                    } else {
                        inspectIntegrations()
                    }
                }
            }
            guard let rows = report?.connections else { connectionsStatus = "Inspection failed. Check selected paths."; return }
            if localConnections != rows { localConnections = rows }
            connectionsStatus = "\(rows.count) local configurations found. This is not a live tunnel connectivity test."
        }
    }

    func importConnection(_ existing: String? = nil) {
        guard !profileBusy, profileStoreReadable, savedProfiles.count < 16 else { return }
        let path: String
        if let existing { path = existing } else {
            let picker = NSOpenPanel()
            picker.canChooseFiles = true; picker.canChooseDirectories = false
            picker.allowsMultipleSelection = false
            picker.directoryURL = paths.home.appendingPathComponent(".codex-free")
            guard picker.runModal() == .OK, let url = picker.url else { return }
            path = url.path
        }
        guard FileManager.default.isReadableFile(atPath: path),
              path != workspaceConfig, !savedProfiles.contains(where: { $0.configuration == path }) else {
            settingsMessage = "This configuration is already registered or unreadable."
            return
        }
        let picker = NSOpenPanel()
        picker.canChooseFiles = false; picker.canChooseDirectories = true
        picker.allowsMultipleSelection = false
        picker.message = "Choose the workspace this connection may access."
        guard picker.runModal() == .OK, let directory = picker.url else { return }
        let alert = NSAlert()
        alert.messageText = "Name this connection"
        alert.informativeText = "Import a configuration reference only. No server will start."
        let name = NSTextField(string: localConnections.first(where: { $0.path == path }).map(connectionLabel) ?? URL(fileURLWithPath: path).deletingPathExtension().lastPathComponent)
        name.frame = NSRect(x: 0, y: 0, width: 300, height: 24)
        alert.accessoryView = name
        alert.addButton(withTitle: "Import")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        let profile = SavedBridgeProfile(name: name.stringValue.trimmingCharacters(in: .whitespacesAndNewlines),
            project: directory.path, configuration: path, executable: executable, port: "", capture: "")
        guard profile.valid, !savedProfiles.contains(where: { $0.name == profile.name }),
              storeProfiles(savedProfiles + [profile]) else {
            settingsMessage = "Use a unique name and valid absolute paths."
            return
        }
        settingsMessage = "Connection imported. Select it to inspect or edit integrations."
        refreshConnections()
    }

    func editTunnel(_ action: String) {
        guard mcpInspection == nil, !profileBusy, configuration.hasPrefix("/"),
              let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else {
            tunnelStatus = "Choose a configuration and finish current operations."
            return
        }
        let selected = configuration, generation = mcpConfigurationGeneration
        var payload: [String: Any] = ["action": action]
        if action == "tunnel-save" {
            guard let revision = tunnelRevision else {
                tunnelStatus = "Load the selected configuration before saving."
                return
            }
            let alert = NSAlert()
            alert.messageText = "Save native tunnel configuration?"
            alert.informativeText = "The runtime key is stored in a separate private local file. Existing key files are not replaced. Configuration changes take effect after the affected bridge restarts. No server will be started or stopped."
            alert.addButton(withTitle: "Save")
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn, configuration == selected,
                  mcpConfigurationGeneration == generation else { return }
            payload["revision"] = revision
            payload["tunnelId"] = tunnelID
            payload["apiKeyRef"] = tunnelReference
            payload["key"] = tunnelKey
            payload["removeLegacy"] = tunnelRemoveLegacy
        }
        guard let input = try? JSONSerialization.data(withJSONObject: payload), input.count <= 1024 else {
            tunnelStatus = "Setup exceeds the 1 KiB input limit. Use a shorter reference or Terminal quickstart."
            return
        }
        tunnelKey = ""
        let env = paths.environment(base: ProcessInfo.processInfo.environment), home = paths.home
        let request = UUID()
        mcpInspection = request
        tunnelStatus = "Updating local tunnel settings…"
        Task {
            let result = await Task.detached(priority: .utility) {
                guard let output = try? runUtility("/usr/bin/env", arguments: ["python3", "-I", "-B", helper.path,
                    "--config", selected, "--mcp-editor"], cwd: home, environment: env,
                    input: input, retainedOutputLimit: 65_536), output.status == 0 else { return nil as MCPFormResponse? }
                return try? JSONDecoder().decode(MCPFormResponse.self, from: Data(output.text.utf8))
            }.value
            guard mcpInspection == request else { return }
            mcpInspection = nil
            guard mcpConfigurationGeneration == generation else { return }
            guard let result, result.error == nil else {
                tunnelRevision = nil
                tunnelStatus = "Setup failed. Check the selected path, tunnel ID, key/reference and legacy authentication option; reload before retrying."
                return
            }
            if let fields = result.fields, let revision = result.revision {
                tunnelRevision = revision
                tunnelID = fields["tunnelId"] ?? ""
                tunnelReference = fields["apiKeyRef"] ?? ""
                tunnelRemoveLegacy = false
                tunnelStatus = fields["legacy"] == "true" ? "Legacy HTTP authentication detected. Explicitly approve conversion to a native tunnel." : "Settings loaded. Enter a new key or reuse a credential reference."
            } else if result.saved == true {
                tunnelRevision = nil
                tunnelReference = ""
                tunnelRemoveLegacy = false
                mcpInventory = nil; mcpEditorRevision = nil
                tunnelStatus = "Saved locally. Load to view the credential reference. Restart only this bridge when ready."
                refreshConnections()
            }
        }
    }

    func inspectIntegrations() {
        guard mcpInspection == nil else { return }
        guard configuration.hasPrefix("/"),
              let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else {
            mcpStatus = "Select an absolute configuration path and verify the installed inspection helper."
            return
        }
        let selected = configuration
        let generation = mcpConfigurationGeneration
        let env = paths.environment(base: ProcessInfo.processInfo.environment)
        let home = paths.home
        let request = UUID()
        mcpInspection = request
        mcpStatus = "Inspecting explicitly configured entries…"
        Task {
            let inventory = await Task.detached(priority: .utility) {
                guard let result = try? runUtility("/usr/bin/env", arguments: ["python3", "-I", "-B", helper.path,
                    "--config", selected, "--mcp-editor"], cwd: home, environment: env,
                    input: Data("{\"action\":\"inspect\"}".utf8),
                    retainedOutputLimit: 65_536), result.status == 0 else { return nil as MCPInventory? }
                return MCPInventory.parse(result.text)
            }.value
            guard mcpInspection == request else { return }
            mcpInspection = nil
            guard mcpConfigurationGeneration == generation else { return }
            displayMCPInventory(inventory)
        }
    }

    private func displayMCPInventory(_ inventory: MCPInventory?) {
        mcpInventory = inventory
        mcpEditorNames = inventory?.names?.compactMap { $0 } ?? []
        if let inventory, inventory.issue == nil {
            mcpStatus = inventory.truncated ? "Showing \(inventory.rows.count) of \(inventory.total) entries." :
                (inventory.total == 0 ? "No explicit MCP entries in this configuration. Select the bridge profile that owns the integration." : "\(inventory.total) explicitly configured entries.")
        } else {
            mcpStatus = "Could not inspect the selected integration configuration."
        }
    }

    func editIntegration(_ action: String, preset: Bool = false, http: Bool = false, template: String? = nil) {
        guard mcpInspection == nil, !profileBusy, configuration.hasPrefix("/"),
              let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else {
            mcpEditorStatus = "Choose a configuration and wait for current operations to finish."
            return
        }
        if preset { mcpEditorName = "Roblox_Studio" }
        if template == "github" { mcpEditorName = "GitHub" }
        if template == "playwright" { mcpEditorName = "Playwright" }
        let selected = configuration, name = mcpEditorName, generation = mcpConfigurationGeneration
        var payload: [String: Any] = ["action": action, "name": name]
        if preset { payload["preset"] = true }
        if http { payload["preset"] = "http" }
        if let template { payload["preset"] = template }
        if action == "save" || action == "remove" {
            guard let revision = mcpEditorRevision, name == mcpEditorLoadedName, selected == mcpEditorLoadedConfig else {
                mcpEditorStatus = "Load this entry before saving or removing it."
                return
            }
            payload["revision"] = revision
            if action == "save" { payload["fields"] = mcpEditorFields }
        }
        guard let input = try? JSONSerialization.data(withJSONObject: payload), input.count <= 1024 else {
            mcpEditorStatus = "Form exceeds the 1 KiB editor request limit; use the configuration file for large entries."
            return
        }
        if action == "save" || action == "remove" {
            let alert = NSAlert()
            alert.messageText = "Apply MCP change?"
            alert.informativeText = "Change this selected configuration? Only trust servers you intend to run. A backup is retained. Restart this bridge and refresh client tools afterward. No server is started now."
            alert.addButton(withTitle: "Apply")
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn, configuration == selected, mcpConfigurationGeneration == generation else { return }
        }
        let env = paths.environment(base: ProcessInfo.processInfo.environment), home = paths.home
        let request = UUID()
        mcpInspection = request
        mcpEditorStatus = "Working with local configuration…"
        Task {
            let result = await Task.detached(priority: .utility) {
                guard let output = try? runUtility("/usr/bin/env", arguments: ["python3", "-I", "-B", helper.path,
                    "--config", selected, "--mcp-editor"], cwd: home, environment: env,
                    input: input, retainedOutputLimit: 65_536), output.status == 0 else { return nil as MCPFormResponse? }
                let decoder = JSONDecoder()
                decoder.keyDecodingStrategy = .convertFromSnakeCase
                return try? decoder.decode(MCPFormResponse.self, from: Data(output.text.utf8))
            }.value
            guard mcpInspection == request else { return }
            mcpInspection = nil
            guard mcpConfigurationGeneration == generation else { return }
            guard let result, result.error == nil else {
                mcpEditorRevision = nil
                mcpEditorStatus = "Operation failed. Check the fields, permissions and selected file, or reload after a change."
                return
            }
            if let names = result.names {
                mcpEditorNames = names
                mcpEditorStatus = "\(names.count) of \(result.total ?? names.count) explicit entries. Select a name and load it."
            } else if let fields = result.fields, let revision = result.revision {
                mcpEditorFields = fields
                mcpEditorRevision = revision
                mcpEditorLoadedName = name; mcpEditorLoadedConfig = selected
                mcpEditorStatus = (result.exists == true ? "Existing entry loaded. " : "New entry ready. ") +
                    (result.protected == true ? "Additional protected settings will be preserved. " : "") + "Review fields, then save."
            } else if result.saved == true {
                mcpEditorRevision = nil
                mcpEditorStatus = result.unchanged == true ? "No changes. No restart or backup needed." :
                    "Saved with backup. Restart the selected bridge and refresh client tools when ready."
                mcpEditorNames = result.inventory?.names?.compactMap { $0 } ?? []
                mcpInventory = result.inventory
                mcpStatus = "\(result.inventory?.total ?? 0) explicitly configured entries. Live connectivity is not checked."
            }
        }
    }

    func copyToolSetup(profile: String, tools: [String] = [], reviewAccess: Bool = false) {
        guard let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else { return }
        func quote(_ value: String) -> String {
            "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
        }
        var command = "python3 -I -B " + quote(helper.path) + " --provision " + quote(profile) + " --install"
        for tool in tools { command += " --tool " + quote(tool) }
        if reviewAccess {
            let target = commandConfiguration
            guard commandPermissionBlocker == nil, !commandTargetHasListener(target),
                  target.hasPrefix("/"), !target.contains("\0"),
                  FileManager.default.isReadableFile(atPath: target) else {
                commandReview = "Stop the relevant bridge and choose an existing configuration first."
                return
            }
            command += " --config " + quote(target)
        }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(command, forType: .string)
        commandReview = "Setup command copied. Paste into Terminal to run the reviewed setup."
    }

    func installReviewedTools() {
        if let blocker = installBlocker {
            commandReview = blocker
            return
        }
        guard let plan = commandPlan else { return }
        reviewCommands(profile: plan.profile, tools: plan.selected ?? [], expected: plan)
    }

    var installBlocker: String? {
        commandInstallBlocker(plan: commandPlan, busy: commandReviewBusy || maintenanceBusy,
                              running: active || externalListener)
    }

    var bulkInstallBlocker: String? {
        commandBulkInstallBlocker(busy: commandReviewBusy || maintenanceBusy, running: active || externalListener)
    }

    func installAllMissingTools() {
        if let blocker = bulkInstallBlocker {
            commandReview = blocker
            return
        }
        // A fresh complete category plan, not the last targeted row.
        // The exact packages still require native confirmation and revalidation.
        reviewCommands(profile: commandCategory, confirmBulk: true)
    }

    func reviewCommands(profile: String = "performance", tools: [String] = [], expected: BrewProvisionPlan? = nil,
                        confirmBulk: Bool = false) {
        guard !commandReviewBusy, !maintenanceBusy else { return }
        let selected = commandConfiguration, generation = commandReviewGeneration
        guard selected.hasPrefix("/"), !selected.contains("\0"),
              FileManager.default.isReadableFile(atPath: selected) else {
            commandReview = "Choose a readable, existing configuration first."
            return
        }
        // Only use the installed helper, not a project-provided script.
        guard let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else {
            commandReview = "Command inventory is unavailable in this build. Install the current manager, or run the source checkout's development_tools.py locally."
            return
        }
        let env = paths.environment(base: ProcessInfo.processInfo.environment)
        commandReviewBusy = true
        commandPlan = nil
        commandInventory = []
        selectedCommands.removeAll()
        commandReview = "Inspecting the selected configuration and launch PATH…"
        let home = paths.home
        let toolArgs = tools.flatMap { ["--tool", $0] }
        let copyArgs = commandCopySource.isEmpty || commandCopySource == selected ? [] : ["--copy-permissions-from", commandCopySource]
        let reviewArgs = ["python3", "-I", "-B", helper.path, "--config", selected, "--review-profile", profile] + toolArgs + copyArgs
        let provisionArgs = ["python3", "-I", "-B", helper.path, "--provision", profile] + toolArgs
        Task {
            let snapshot = await Task.detached(priority: .utility) {
                let report = try? runUtility("/usr/bin/env", arguments: reviewArgs, cwd: home, environment: env, retainedOutputLimit: 65_536)
                return report.flatMap { $0.status == 0 ? CommandReviewSnapshot.parse($0.text) : nil }
            }.value
            defer { commandReviewBusy = false }
            guard commandConfiguration == selected, commandReviewGeneration == generation else {
                commandReview = "Configuration selection changed. Review again."
                return
            }
            // Never surface arbitrary helper stderr or configuration content.
            if let snapshot {
                let rows = snapshot.rows
                commandInventory = rows
                commandReview = "\(rows.filter { $0.availability == "Found on PATH" }.count) found · \(rows.filter { $0.availability == "Not found" }.count) missing. Inventory reflects the selected file and manager PATH, not a running server."
            } else {
                commandReview = "Command inventory failed. Check Python 3, the selected configuration and file permissions."
                return
            }
            guard let plan = snapshot?.plan else {
                commandReview += "\nInstallation plan unavailable. Use Copy tool setup for terminal diagnostics."
                return
            }
            commandPlan = plan
            if let blocked = plan.blocked {
                commandReview += "\n\n" + blocked
                return
            }
            guard let step = plan.installStep else {
                commandReview += plan.packages.isEmpty ? "\nNo mapped packages need installation for the \(profile) profile." : "\nInstallation plan cannot be run safely in the manager. Use Copy tool setup."
                return
            }
            guard !maintenanceBusy else {
                commandReview += "\nAnother maintenance operation is running."
                return
            }
            guard expected != nil || (confirmBulk && profile == commandCategory && tools.isEmpty && plan.selected == nil) else {
                commandReview += "\nUse Install all missing tools for the full profile, or Install reviewed package for a targeted plan."
                return
            }
            guard expected == nil || expected == plan else {
                commandReview += "\nInstallation plan changed; review the updated list before installing."
                return
            }
            let alert = NSAlert()
            alert.messageText = confirmBulk ? "Install all supported missing tools?" : "Install reviewed developer tools?"
            alert.informativeText = plan.packages.joined(separator: ", ") + "\n\n" +
                step.joined(separator: " ") +
                "\n\nHomebrew may install or update dependencies. This does not grant command permissions." +
                (active || externalListener ? "\n\nA bridge is running or its port is occupied. Stopping it first is recommended. Installing packages will not stop it or change its configuration. Restart it later to refresh PATH." : "")
            alert.addButton(withTitle: "Install")
            alert.addButton(withTitle: "Not now")
            guard alert.runModal() == .alertFirstButtonReturn,
                  !maintenanceBusy, commandConfiguration == selected, commandReviewGeneration == generation else { return }
            maintenanceBusy = true
            defer { maintenanceBusy = false }
            commandReview = "Installing reviewed developer tools…"
            commandPlan = nil
            let installed = await Task.detached(priority: .utility) {
                // Bind the local click to the exact package list and executable.
                guard let fresh = try? runUtility("/usr/bin/env",
                    arguments: provisionArgs,
                    cwd: home, environment: env), fresh.status == 0,
                    BrewProvisionPlan.parse(fresh.text) == plan else {
                    return (false, "Installation plan changed; review again.")
                }
                var installEnv = env
                installEnv["PATH"] = (env["PATH"] ?? "").split(separator: ":")
                    .map(String.init).filter { $0.hasPrefix("/") &&
                        URL(fileURLWithPath: $0).resolvingSymlinksInPath() != home.resolvingSymlinksInPath() }
                    .joined(separator: ":")
                installEnv["HOMEBREW_NO_AUTO_UPDATE"] = "1"
                installEnv["HOMEBREW_NO_INSTALL_UPGRADE"] = "1"
                installEnv["HOMEBREW_NO_INSTALL_CLEANUP"] = "1"
                guard let output = try? runUtility(step[0], arguments: Array(step.dropFirst()),
                    cwd: home, environment: installEnv), output.status == 0 else {
                    return (false, "Installation stopped. Some packages may have changed; use the terminal setup fallback for details.")
                }
                guard let verified = try? runUtility("/usr/bin/env",
                    arguments: provisionArgs,
                    cwd: home, environment: env), verified.status == 0,
                    let after = BrewProvisionPlan.parse(verified.text), after.blocked == nil,
                    after.manager == plan.manager, after.requested_commands == plan.requested_commands,
                    after.packages.isEmpty else {
                    return (false, "Package manager returned, but fresh PATH discovery is incomplete. Reopen the manager and review again.")
                }
                return (true, "Installation complete; command permissions remain unchanged. Restart a running bridge to refresh PATH.")
            }.value
            guard commandConfiguration == selected, commandReviewGeneration == generation else {
                commandReview = installed.1 + " Configuration selection changed; review again."
                return
            }
            if let updated = await Task.detached(priority: .utility, operation: {
                try? runUtility("/usr/bin/env",
                    arguments: ["python3", "-I", "-B", helper.path, "--config", selected, "--review-profile", profile] + copyArgs,
                    cwd: home, environment: env, retainedOutputLimit: 65_536)
            }).value, updated.status == 0, commandConfiguration == selected, commandReviewGeneration == generation,
                let refreshed = CommandReviewSnapshot.parse(updated.text) {
                commandInventory = refreshed.rows
                commandPlan = refreshed.plan
                commandReview = installed.1 + " Inventory and installation plan refreshed."
            } else {
                commandReview = installed.1
            }
        }
    }

    func start() {
        guard !startingAll, onAllStopped == nil else { return }
        validate(startAfter: true)
    }

    func startProfile(_ profile: SavedBridgeProfile) {
        guard !profileBusy, !profileRunning(profile) else { return }
        loadProfile(profile)
        if selectedProfile == profile.name { start() }
    }

    func cancelStart() {
        guard pendingStart != nil || startingAll else { return }
        pendingStart = nil
        startSequence = nil
        startingAll = false
        diagnosticMessage = "Start cancelled while validation finishes."
    }

    func startAll() {
        guard !profileBusy, onAllStopped == nil else { return }
        let profiles = savedProfiles.filter { !profileRunning($0) }
        guard !profiles.isEmpty else { return }
        let id = UUID()
        startSequence = id
        startingAll = true
        startNext(profiles[...], sequence: id)
    }

    private func startNext(_ profiles: ArraySlice<SavedBridgeProfile>, sequence: UUID) {
        guard startSequence == sequence else { return }
        guard let profile = profiles.first else {
            startSequence = nil
            startingAll = false
            settingsMessage = "Finished starting saved profiles. Check each profile’s status."
            return
        }
        selectProfile(profile)
        validate(startAfter: true) { [weak self] in
            self?.startNext(profiles.dropFirst(), sequence: sequence)
        }
    }

    private func startStatus(_ value: String) {
        status = value
        if profileStates[slot] != value { profileStates[slot] = value }
    }

    func selectStagedRelease() {
        guard !maintenanceBusy else { return }
        refreshStagedCandidate()
        guard let candidate = stagedCandidate, executable != candidate.path else { return }
        executable = candidate.path
        report = nil
        diagnosticMessage = "Staged release selected. Validate it or start the bridge when ready."
    }

    func refreshStagedCandidate() {
        let current = paths.stagedRelease
        if stagedCandidate != current { stagedCandidate = current }
    }

    func validate(startAfter: Bool = false, finished: (() -> Void)? = nil) {
        guard !active, !maintenanceBusy else { finished?(); return }
        let fm = FileManager.default
        var isDir: ObjCBool = false
        guard project.hasPrefix("/"), fm.fileExists(atPath: project, isDirectory: &isDir), isDir.boolValue,
              configuration.hasPrefix("/"), fm.isReadableFile(atPath: configuration),
              paths.canLaunch(executable) else {
            startStatus("Check project, configuration and executable paths")
            addEvent("Start rejected: invalid paths")
            finished?()
            return
        }
        guard let ports = portArguments(developmentPort) else {
            startStatus("Port must be blank or 1024–65535")
            finished?()
            return
        }
        let selectedPort = developmentPort
        let selectedSlot = slot
        let selectedConfiguration = configuration
        let startID = startAfter ? UUID() : nil
        let arguments = ["--work-dir", project, "--config", configuration] + tuning.arguments() + transcriptAccess.arguments + ports
        let binary = executable
        let cwd = URL(fileURLWithPath: project, isDirectory: true)
        let env = paths.environment(base: ProcessInfo.processInfo.environment)
        maintenanceBusy = true
        pendingStart = startID
        report = nil
        diagnosticMessage = "Validating selected configuration..."
        Task {
            defer { finished?() }
            let checkedAndOccupied = await Task.detached(priority: .utility) {
                guard let stamp = BridgeConfigurationStamp(selectedConfiguration),
                      let result = try? runUtility(binary, arguments: arguments + ["--check-config"],
                    cwd: cwd, environment: env), result.status == 0 else {
                    return (nil as BridgeReport?, false, nil as BridgeConfigurationStamp?, nil as String?)
                }
                let report = BridgeReport.parse(result.text)
                let tunnel = startAfter && report?.tunnelConfigured == true ? configuredTunnelIdentity(selectedConfiguration) : nil
                return (report, startAfter && portOccupied(report?.port), Optional(stamp), tunnel)
            }.value
            let checked = checkedAndOccupied.0
            maintenanceBusy = false
            guard pendingStart == startID else { return }
            pendingStart = nil
            guard selectedSlot == self.slot, selectedPort == self.developmentPort,
                  arguments == ["--work-dir", self.project, "--config", self.configuration] + self.tuning.arguments() + self.transcriptAccess.arguments + ports,
                  binary == self.executable else {
                diagnosticMessage = "Selected settings changed during validation; validate again."
                if startAfter { startStatus("Settings changed during validation") }
                return
            }
            report = checked
            guard let checked, checked.valid else {
                diagnosticMessage = "Validation failed. Check paths, CLI compatibility and settings in Terminal."
                if startAfter { startStatus("Configuration invalid") }
                return
            }
            diagnosticMessage = checked.safeToLaunch ? "Configuration valid." : "Configure a native tunnel or bearer authentication first."
            guard startAfter else { return }
            guard let stamp = checkedAndOccupied.2, BridgeConfigurationStamp(selectedConfiguration) == stamp,
                  !checked.tunnelConfigured || checkedAndOccupied.3 != nil else {
                startStatus("Configuration changed or tunnel identity unavailable")
                addEvent("Start blocked: validate the configuration again.")
                return
            }
            let identity = BridgeLaunchIdentity(port: checked.port, tunnel: checkedAndOccupied.3)
            guard !runs.conflicts(identity) else {
                startStatus("Port or tunnel already managed")
                addEvent("Start blocked: another managed profile uses this port or tunnel.")
                return
            }
            if checkedAndOccupied.1 {
                externalListener = true
                startStatus("External listener · stop in Terminal")
                addEvent("Start blocked: configured port is already occupied.")
                return
            }
            guard checked.safeToLaunch else {
                startStatus("Authentication required")
                addEvent("Start blocked: no tunnel or bearer authentication configured.")
                return
            }
            externalListener = false
            launch(arguments: arguments + ["--require-authentication"], binary: binary, cwd: cwd,
                   environment: env, target: selectedSlot, identity: identity)
        }
    }

    private func launch(arguments: [String], binary: String, cwd: URL, environment: [String: String],
                        target: BridgeProfileSlot, identity: BridgeLaunchIdentity) {
        guard paths.canLaunch(binary) else {
            startStatus("Selected executable is unavailable")
            addEvent("Launch blocked: select an available executable.")
            return
        }
        let run = OwnedBridgeRun(selection: selection, identity: identity)
        let child = run.process
        child.executableURL = URL(fileURLWithPath: binary)
        child.arguments = arguments
        child.currentDirectoryURL = cwd
        child.environment = environment
        child.standardInput = FileHandle.nullDevice
        let pipe = run.pipe
        child.standardOutput = pipe
        child.standardError = pipe
        let id = run.id
        let reader = EventReader()
        pipe.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let data = handle.availableData
            if data.isEmpty { handle.readabilityHandler = nil; return }
            let updates = reader.feed(data)
            if !updates.isEmpty {
                Task { @MainActor [weak self] in
                    guard let self, let current = self.runs[target], current.id == id else { return }
                    for event in updates { self.receive(event, run: current, at: target) }
                }
            }
        }
        child.terminationHandler = { [weak self] finished in
            let exit = finished.terminationStatus
            Task { @MainActor [weak self] in
                guard let self, let ended = self.runs.retire(target, launchID: id) else { return }
                ended.pipe.fileHandleForReading.readabilityHandler = nil
                ended.status = exit == 0 ? "Stopped" : "Exited (status \(exit))"
                self.record("Server exited with status \(exit).", run: ended, at: target)
                if ended.restart, self.slot == target { self.start() }
                self.completeShutdownIfIdle()
            }
        }
        guard runs.reserve(run, at: target) else {
            pipe.fileHandleForReading.readabilityHandler = nil
            startStatus("Profile, port or tunnel already managed")
            return
        }
        do {
            try child.run()
            persistPaths(executable: binary)
            record("Started server process.", run: run, at: target)
        } catch {
            pipe.fileHandleForReading.readabilityHandler = nil
            _ = runs.retire(target, launchID: id)
            run.status = "Launch failed"
            record("Launch failed. Check paths and executable permissions.", run: run, at: target)
        }
    }

    private func receive(_ event: BridgeEvent, run: OwnedBridgeRun, at target: BridgeProfileSlot) {
        if run.status == "Stopping" || run.status == "Shutdown pending" { return }
        switch event {
        case .listening: run.status = "Local server listening"; record("Local MCP server started.", run: run, at: target)
        case .ready: run.status = "Tunnel ready (reported)"; record("Server reported tunnel readiness.", run: run, at: target)
        case .reconnecting: run.status = "Tunnel reconnecting"; record("Server is attempting tunnel recovery.", run: run, at: target)
        case .toolCount(let n): run.toolCount = n; record("\(n) tools loaded.", run: run, at: target)
        }
    }

    func stop() { stop(slot) }
    func stopProfile(_ profile: SavedBridgeProfile) { stop(.saved(profile.name)) }
    func restart() { stop(slot, restart: true) }

    private func stop(_ target: BridgeProfileSlot, restart: Bool = false) {
        guard let run = runs[target] else { return }
        run.restart = restart
        guard run.status != "Stopping" else { return }
        run.status = "Stopping"
        record("Requested graceful shutdown.", run: run, at: target)
        run.requestStop()
        let id = run.id
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: 12_000_000_000)
            guard let self, let current = self.runs[target], current.id == id, current.status == "Stopping" else { return }
            current.restart = false
            current.status = "Shutdown pending"
            self.record("The owned process is still exiting.", run: current, at: target)
        }
    }

    func stopAll(completion: (() -> Void)? = nil) {
        cancelStart()
        onAllStopped = completion ?? onAllStopped
        for target in runs.slots { stop(target) }
        completeShutdownIfIdle()
    }

    func cancelShutdownReply() { onAllStopped = nil }

    private func completeShutdownIfIdle() {
        guard runs.count == 0 else { return }
        let completion = onAllStopped
        onAllStopped = nil
        completion?()
    }

    func refreshStorage(message: String? = nil) {
        guard !maintenanceBusy else { return }
        maintenanceBusy = true
        maintenanceMessage = "Measuring disk usage..."
        let p = paths
        Task {
            let result = await Task.detached(priority: .utility) {
                (diskKiB(p.storageRoot), FileManager.default.fileExists(atPath: p.debugCache.path) ? diskKiB(p.debugCache) : 0)
            }.value
            totalKiB = result.0
            debugKiB = result.1
            let measuredAt = Date().formatted(date: .omitted, time: .shortened)
            maintenanceMessage = result.0 == nil ? "Could not measure installation." : (message ?? "Disk usage measured at \(measuredAt).")
            maintenanceBusy = false
        }
    }

    private func invalidateMemory() {
        probeSemanticAccess = .configured
        memoryHealth = nil
        captureMemoryHealth = nil
        probeReport = nil
        probeStatus = "Selected paths or access changed; run a new check."
        memoryStatus = "Selected paths changed; inspect again."
    }

    func probeMemory() {
        guard !probeBusy, !memoryBusy, !maintenanceBusy else { return }
        let query = probeQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        let budget = probeBudget
        let project = self.project, configuration = self.configuration, executable = self.executable
        let access = transcriptAccess
        let semanticAccess = probeSemanticAccess
        guard !query.isEmpty, query.utf8.count <= 1024, !query.contains("\0"),
              [4096,8192,32768].contains(budget),
              project.hasPrefix("/"), configuration.hasPrefix("/"), executable.hasPrefix("/") else {
            probeReport = nil
            probeStatus = "Enter 1–1024 UTF-8 bytes and select valid paths."
            return
        }
        let originalQuery = probeQuery
        let env = paths.environment(base: ProcessInfo.processInfo.environment)
        probeReport = nil
        probeBusy = true
        probeStatus = "Checking the selected archive locally…"
        Task {
            let result = await Task.detached(priority: .utility) {
                let args = ["context-history","chat-preview","--conversation","probe-" + UUID().uuidString,
                            "--context-bytes",String(budget),"--include-project-memory","--metadata-only",
                            "--work-dir",project,"--config",configuration] + access.arguments + semanticAccess.semanticArguments
                guard let run = try? runUtility(executable, arguments: args,
                    cwd: URL(fileURLWithPath: project,isDirectory: true), environment: env,
                    input: Data(query.utf8)), run.status == 0 else { return nil as RecallProbeReport? }
                return RecallProbeReport.parse(run.text,budget:budget)
            }.value
            probeBusy = false
            guard self.project == project, self.configuration == configuration, self.executable == executable,
                  self.transcriptAccess == access, self.probeSemanticAccess == semanticAccess, self.probeQuery == originalQuery, self.probeBudget == budget else {
                probeStatus = "Selection changed; run a new check."
                return
            }
            probeReport = result
            probeStatus = result == nil ? "Check unavailable. Verify transcript access and select an updated executable." :
                "Local check complete. A match is not proof of accurate or complete recall."
        }
    }

    func inspectMemory() {
        guard !memoryBusy, !maintenanceBusy else { return }
        let project = self.project, configuration = self.configuration, executable = self.executable
        let capture = self.captureConfiguration
        let access = transcriptAccess
        guard project.hasPrefix("/"), executable.hasPrefix("/"),
              configuration.hasPrefix("/") || capture.hasPrefix("/") else {
            memoryHealth = nil
            captureMemoryHealth = nil
            memoryStatus = "Select absolute project and executable paths and at least one configuration file."
            return
        }
        let env = paths.environment(base: ProcessInfo.processInfo.environment)
        memoryBusy = true
        memoryHealth = nil
        captureMemoryHealth = nil
        memoryStatus = "Inspecting local archive metadata…"
        Task {
            let result = await Task.detached(priority: .utility) {
                func inspect(_ path: String, override: [String]) -> MemoryHealth? {
                    guard path.hasPrefix("/"), let result = try? runUtility(executable,
                        arguments: ["context-history", "memory-health", "--work-dir", project, "--config", path] + override,
                        cwd: URL(fileURLWithPath: project, isDirectory: true), environment: env),
                        result.status == 0 else { return nil }
                    return MemoryHealth.parse(result.text)
                }
                let main = inspect(configuration, override: access.arguments)
                return (main, capture == configuration && access == .configured ? main : inspect(capture, override: []))
            }.value
            memoryBusy = false
            guard self.project == project, self.configuration == configuration, self.executable == executable,
                  self.captureConfiguration == capture, self.transcriptAccess == access else {
                memoryStatus = "Selected paths changed; inspect again."
                return
            }
            memoryHealth = result.0
            captureMemoryHealth = result.1
            if result.0 != nil {
                memoryStatus = "Selected configuration and launch policy inspected. Running bridge settings may differ until restart."
            } else if result.1 != nil {
                memoryStatus = "Capture helper inspected. Check the main bridge configuration to compare the two archives."
            } else {
                memoryStatus = "Inspection unavailable. Check the selected paths and bridge version."
            }
        }
    }

    func cleanDebug() {
        guard runs.count == 0, !maintenanceBusy else { return }
        maintenanceBusy = true
        maintenanceMessage = "Cleaning generated debug build artifacts..."
        let p = paths
        Task {
            let result = await Task.detached(priority: .utility) { () -> Bool in
                guard p.cleanTargetIsSafe() else { return false }
                if !FileManager.default.fileExists(atPath: p.debugCache.path) { return true }
                let cargo = "/opt/homebrew/bin/cargo"
                let args = ["clean", "--profile", "dev", "--target-dir", p.checkout.appendingPathComponent("target").path, "--offline"]
                guard let output = try? runUtility(cargo, arguments: args, cwd: p.checkout,
                    environment: p.environment(base: ProcessInfo.processInfo.environment)) else { return false }
                return output.status == 0
            }.value
            maintenanceBusy = false
            refreshStorage(message: result ? "Debug cache cleaned. Release executable retained." : "Cleanup failed or target was unsafe.")
        }
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    private var terminationRequest: UUID?

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        let controller = BridgeController.shared
        controller.cancelStart()
        if controller.maintenanceBusy || controller.commandReviewBusy { return .terminateCancel }
        guard controller.runningCount > 0 else { return .terminateNow }
        if terminationRequest != nil { return .terminateLater }
        let request = UUID()
        terminationRequest = request
        controller.stopAll {
            guard self.terminationRequest == request else { return }
            self.terminationRequest = nil
            sender.reply(toApplicationShouldTerminate: true)
        }
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: 13_000_000_000)
            guard let self, self.terminationRequest == request else { return }
            self.terminationRequest = nil
            controller.cancelShutdownReply()
            sender.reply(toApplicationShouldTerminate: false)
        }
        return .terminateLater
    }
}

enum Page: String, CaseIterable, Identifiable {
    case bridge = "Workspace", profiles = "Profiles", integrations = "Integrations", performance = "Performance", memory = "Memory", storage = "Storage", diagnostics = "Diagnostics", settings = "Settings"
    var id: String { rawValue }
    var displayName: String {
        switch self {
        case .profiles: return "Connections"
        case .integrations: return "Attached tools"
        default: return rawValue
        }
    }
    var symbol: String {
        switch self {
        case .bridge: return "point.3.connected.trianglepath.dotted"
        case .profiles: return "server.rack"
        case .integrations: return "puzzlepiece.extension"
        case .memory: return "brain"
        case .storage: return "internaldrive"
        case .performance: return "speedometer"
        case .diagnostics: return "stethoscope"
        case .settings: return "gearshape"
        }
    }
}

private enum InterfaceMetrics {
    static let pageInset: CGFloat = 26
    static let sectionGap: CGFloat = 18
    static let cardInset: CGFloat = 16
    static let cardRadius: CGFloat = 12
    static let sidebarWidth: CGFloat = 224
    static let sidebarInset: CGFloat = 14
    static let navHeight: CGFloat = 40
    static let navRadius: CGFloat = 8
    static let smallGap: CGFloat = 6
    static let borderOpacity = 0.12
    static let canvasLight = Color(white: 250.0 / 255)
    static let canvasDark = Color(white: 25.0 / 255)
    static let railLight = Color(white: 244.0 / 255)
    static let railDark = Color(white: 22.0 / 255)
    static let cardDark = Color(white: 34.0 / 255)
    static let accentLight = Color(white: 38.0 / 255)
    static let accentDark = Color(white: 224.0 / 255)
}

private enum AppIdentity {
    static let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "Development"
    static let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String
    static var display: String { build.map { "v\(version) · build \($0)" } ?? version }
}

private struct WorkspaceCard<Content: View>: View {
    @Environment(\.colorScheme) private var scheme
    let content: Content
    init(@ViewBuilder content: () -> Content) { self.content = content() }
    var body: some View {
        content
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(InterfaceMetrics.cardInset)
            .background(scheme == .dark ? InterfaceMetrics.cardDark : Color.white,
                        in: RoundedRectangle(cornerRadius: InterfaceMetrics.cardRadius))
            .overlay(RoundedRectangle(cornerRadius: InterfaceMetrics.cardRadius)
                .strokeBorder(Color.primary.opacity(InterfaceMetrics.borderOpacity), lineWidth: 1))
    }
}

private struct PageHeading: View {
    let title: String
    let subtitle: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.largeTitle.weight(.semibold)).accessibilityAddTraits(.isHeader)
            Text(subtitle).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct WorkspaceSection<Content: View>: View {
    let title: String
    let content: Content
    init(_ title: String, @ViewBuilder content: () -> Content) {
        self.title = title
        self.content = content()
    }
    var body: some View {
        WorkspaceCard {
            VStack(alignment: .leading, spacing: InterfaceMetrics.smallGap) {
                Text(title).font(.headline).accessibilityAddTraits(.isHeader)
                Divider()
                content
            }
        }
    }
}

// Use an explicit button at every nesting level; native DisclosureGroup
// styling can leave only the chevron interactive in nested content.
private struct ClickableDisclosure<Content: View>: View {
    let title: String
    let externalExpansion: Binding<Bool>?
    let content: Content
    @State private var localExpansion = false

    init(_ title: String, isExpanded: Binding<Bool>? = nil, @ViewBuilder content: () -> Content) {
        self.title = title
        self.externalExpansion = isExpanded
        self.content = content()
    }

    var body: some View {
        let expansion = externalExpansion ?? $localExpansion
        VStack(alignment: .leading, spacing: 8) {
            Button {
                expansion.wrappedValue.toggle()
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: expansion.wrappedValue ? "chevron.down" : "chevron.right")
                        .font(.caption.weight(.semibold))
                        .frame(width: 14)
                        .accessibilityHidden(true)
                    Text(title)
                    Spacer(minLength: 0)
                }
                .frame(maxWidth: .infinity, minHeight: 30, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityValue(expansion.wrappedValue ? "Expanded" : "Collapsed")
            if expansion.wrappedValue {
                content.padding(.leading, 22)
            }
        }
    }
}

private struct MetricTile: View {
    let title: String
    let value: String

    var body: some View {
        WorkspaceCard {
          VStack(alignment: .leading, spacing: InterfaceMetrics.smallGap) {
            Text(title).font(.caption.weight(.medium)).foregroundStyle(.secondary)
            Text(value).font(.title2.weight(.semibold)).monospacedDigit()
                .fixedSize(horizontal: false, vertical: true)
          }
        }
        .accessibilityElement(children: .combine)
    }
}

struct MainView: View {
    @ObservedObject var controller: BridgeController
    @State private var page: Page = .profiles
    @State private var showConnectionSettings = false
    @State private var showDiscoveredConnections = false
    @State private var showIntegrationConnections = false
    @State private var confirmCleanup = false
    @AppStorage("plusAppearance") private var appearance = "System"
    @Environment(\.colorScheme) private var scheme
    private var accent: Color { scheme == .dark ? InterfaceMetrics.accentDark : InterfaceMetrics.accentLight }

    private var sidebar: some View {
        VStack(alignment: .leading, spacing: InterfaceMetrics.smallGap) {
            HStack(spacing: InterfaceMetrics.smallGap) {
                Image(systemName: "terminal.fill").font(.title2).foregroundStyle(accent)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Codex Free Plus").font(.headline).fixedSize(horizontal: false, vertical: true)
                    Text(AppIdentity.display).font(.caption).foregroundStyle(.secondary)
                }
            }
            .padding(.vertical, InterfaceMetrics.sidebarInset)
            Text("WORKSPACE TOOLS").font(.caption2.weight(.semibold)).foregroundStyle(.secondary)
                .padding(.vertical, InterfaceMetrics.smallGap)
            ForEach(Page.allCases) { item in
                Button { page = item } label: {
                    HStack(spacing: InterfaceMetrics.smallGap) {
                        Image(systemName: item.symbol).frame(width: 24)
                        Text(item.displayName).fontWeight(page == item ? .semibold : .regular)
                        Spacer(minLength: 0)
                        if page == item { Image(systemName: "chevron.right").font(.caption2) }
                    }
                    .padding(.horizontal, InterfaceMetrics.smallGap)
                    .frame(height: InterfaceMetrics.navHeight)
                    .contentShape(Rectangle())
                    .foregroundStyle(page == item ? accent : Color.primary)
                    .background(page == item ? accent.opacity(0.14) : Color.clear,
                                in: RoundedRectangle(cornerRadius: InterfaceMetrics.navRadius))
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(page == item ? .isSelected : [])
            }
            Spacer(minLength: InterfaceMetrics.smallGap)
            Divider()
            Label("Managed servers: \(controller.runningCount)",
                  systemImage: controller.runningCount > 0 ? "circle.fill" : "circle")
                .font(.caption).foregroundStyle(.secondary)
                .padding(.vertical, InterfaceMetrics.smallGap)
        }
        .padding(InterfaceMetrics.sidebarInset)
        .frame(width: InterfaceMetrics.sidebarWidth)
        .frame(maxHeight: .infinity, alignment: .topLeading)
        .background(scheme == .dark ? InterfaceMetrics.railDark : InterfaceMetrics.railLight)
    }

    var body: some View {
        HStack(spacing: 0) {
            sidebar
            Divider()
            VStack(spacing: 0) {
                VStack(spacing: 8) {
                HStack(spacing: 10) {
                    Menu {
                        Button("Workspace") { controller.loadWorkspace() }
                        ForEach(controller.savedProfiles) { profile in
                            Button(profile.name) { controller.loadProfile(profile) }
                        }
                    } label: {
                        Label(controller.selectedProfile ?? "Workspace",
                              systemImage: controller.active ? "circle.fill" : "circle")
                            .lineLimit(1)
                    }.disabled(controller.profileBusy || controller.mcpInspection != nil)
                    Text(controller.externalListener && !controller.active ? "External listener" : controller.status)
                        .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    Spacer()
                    Button { controller.start() } label: { Label("Start", systemImage: "play.fill") }
                        .buttonStyle(.borderedProminent)
                        .disabled(controller.active || controller.maintenanceBusy || controller.startingAll)
                    if controller.pendingStart != nil {
                        Button("Cancel start") { controller.cancelStart() }
                    }
                    Button { controller.stop() } label: { Label("Stop", systemImage: "stop.fill") }
                        .disabled(!controller.active || controller.status == "Stopping")
                    Button { controller.restart() } label: { Label("Restart", systemImage: "arrow.clockwise") }
                        .disabled(!controller.active || controller.status == "Stopping" || controller.maintenanceBusy)
                    if controller.runningCount > (controller.active ? 1 : 0) {
                        Button("Stop all") { controller.stopAll() }
                    }
                }
                }
                .padding(.horizontal, InterfaceMetrics.pageInset)
                .padding(.vertical, 12)
                Divider()
                ScrollView {
                    VStack(alignment: .leading, spacing: InterfaceMetrics.sectionGap) {
                        switch page {
                        case .bridge: dashboard
                        case .profiles: profiles
                        case .integrations: integrations
                        case .memory: memoryDashboard
                        case .storage: storage
                        case .performance: performance
                        case .diagnostics: diagnostics
                        case .settings: settings
                        }
                    }
                    .padding(InterfaceMetrics.pageInset)
                    .frame(maxWidth: 850, alignment: .leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            .background(scheme == .dark ? InterfaceMetrics.canvasDark : InterfaceMetrics.canvasLight)
        }
        .frame(minWidth: 880, minHeight: 590)
        .tint(accent)
        .accentColor(accent)
        .onAppear { controller.refreshStagedCandidate() }
        .task { await controller.monitorExternalListeners() }
        .onChange(of: page) { newPage in
            if newPage == .bridge { controller.refreshStagedCandidate() }
        }
        .preferredColorScheme(appearance == "Dark" ? .dark : appearance == "Light" ? .light : nil)
        .confirmationDialog("Remove generated debug artifacts?", isPresented: $confirmCleanup, titleVisibility: .visible) {
            Button("Clean Debug Cache", role: .destructive) { controller.cleanDebug() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Close external builds first. If your browser helper uses a Cargo debug executable, move it to a staged release before cleaning.")
        }
    }

    var dashboard: some View {
        VStack(alignment: .leading, spacing: 20) {
            PageHeading(title: "Engineering workspace", subtitle: "Local bridge and resource management")
            HStack(alignment: .top, spacing: InterfaceMetrics.cardInset) {
                MetricTile(title: "Development server", value: controller.active ? "Active" : controller.externalListener ? "External listener" : "Stopped")
                MetricTile(title: "Tools reported by bridge", value: controller.toolCount.map(String.init) ?? "Not inspected")
            }
            WorkspaceCard {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Bridge configuration").font(.headline)
                    HStack {
                        HStack(spacing: 8) {
                            Circle().fill(controller.active ? Color.accentColor : Color.secondary)
                                .frame(width: 8, height: 8).accessibilityHidden(true)
                            Text(controller.status).font(.headline)
                        }
                        Spacer()
                    }
                    Divider()
                    Text("Project").font(.caption).foregroundStyle(.secondary)
                    Text(controller.project).font(.system(.callout, design: .monospaced)).textSelection(.enabled)
                    if let staged = controller.stagedCandidate {
                        if staged.path == controller.executable {
                            Text("Staged release selected for next launch").font(.caption).foregroundStyle(.secondary)
                        } else {
                            Button("Use staged release for next launch") { controller.selectStagedRelease() }
                                .disabled(controller.maintenanceBusy)
                        }
                    }
                    Button("Refresh staged release") { controller.refreshStagedCandidate() }
                        .disabled(controller.maintenanceBusy)
                    HStack(spacing: 10) {
                        Button { NSWorkspace.shared.open(URL(fileURLWithPath: controller.project)) } label: {
                            Label("Open Project", systemImage: "folder")
                        }
                        Button { page = .integrations } label: {
                            Label("Manage attached tools", systemImage: "puzzlepiece.extension")
                        }
                    }
                }
            }
            Text("Stop any Terminal-started bridge before starting here. Tunnel readiness is reported by the process, not a continuous external connectivity check.")
                .font(.caption).foregroundStyle(.secondary)
            WorkspaceCard {
                LazyVStack(alignment: .leading, spacing: 7) {
                    Text("Session events").font(.headline)
                    if controller.events.isEmpty { Text("No events yet.").foregroundStyle(.secondary) }
                    ForEach(controller.events.indices, id: \.self) { index in
                        Text(controller.events[index]).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    }
                }.frame(maxWidth: .infinity, alignment: .leading)
            }
            Text("Only lifecycle events are shown. Raw server output and secrets are not persisted by this app. Use the original Terminal command for detailed diagnostics.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func size(_ kib: Int64?) -> String {
        guard let kib else { return "Not measured" }
        return ByteCountFormatter.string(fromByteCount: kib * 1024, countStyle: .file)
    }

    var storage: some View {
        VStack(alignment: .leading, spacing: 20) {
            PageHeading(title: "Storage & maintenance", subtitle: "Inspect disk usage and generated build artifacts.")
            HStack(alignment: .top, spacing: InterfaceMetrics.cardInset) {
                MetricTile(title: "Installation", value: size(controller.totalKiB))
                MetricTile(title: "Debug cache", value: size(controller.debugKiB))
            }
            HStack {
                Button("Refresh") { controller.refreshStorage() }.disabled(controller.maintenanceBusy)
                Button("Clean Debug Cache...") { confirmCleanup = true }
                    .disabled(controller.runningCount > 0)
                    .disabled(controller.active || controller.maintenanceBusy)
                if controller.maintenanceBusy { ProgressView().controlSize(.small) }
            }
            Text(controller.maintenanceMessage).foregroundStyle(.secondary)
            Text("Cleanup is restricted to the installed checkout. It never removes the release profile or project files. All builds must be idle before cleaning.")
                .font(.caption).foregroundStyle(.secondary)
        }.onAppear {
            if controller.totalKiB == nil { controller.refreshStorage() }
        }
    }

    private var integrations: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeading(title: "Attached tools", subtitle: "MCP integrations belong to one bridge connection. They share its ChatGPT plugin and tunnel; they are not separate connections.")
            WorkspaceSection("Parent connection") {
                VStack(alignment: .leading, spacing: 8) {
                    Label(controller.selectedProfile ?? "Workspace", systemImage: "server.rack")
                        .font(.title3.weight(.semibold))
                    Text(controller.configuration).font(.caption).foregroundStyle(.secondary)
                        .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                    HStack {
                        Menu("Switch parent connection") {
                            Button("Workspace") { openWorkspace(tools: true) }
                            ForEach(controller.savedProfiles) { profile in
                                Button(profile.name) { openProfile(profile, tools: true) }
                            }
                        }.disabled(controller.profileBusy || controller.mcpInspection != nil)
                        Button("Manage connections") { page = .profiles }
                    }
                    Text("All entries below are read from this configuration. Switching the parent does not start or stop a server.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            externalIntegrations
            WorkspaceSection("Add an attached tool") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Choose a local executable, a remote HTTP MCP endpoint, or an application-specific preset for the parent connection above.")
                        .font(.callout).foregroundStyle(.secondary)
                    Menu("Choose integration") {
                        Button("Custom local (stdio)") { controller.editIntegration("load") }
                        Button("Custom remote (HTTP)") { controller.editIntegration("load", http: true) }
                        Divider()
                        Button("Roblox Studio") { controller.editIntegration("load", preset: true) }
                        Button("GitHub (read-only HTTP)") { controller.editIntegration("load", template: "github") }
                        Button("Playwright (isolated browser)") { controller.editIntegration("load", template: "playwright") }
                    }
                        .disabled(controller.mcpInspection != nil || controller.profileBusy)
                    Text("For Roblox, enable Studio as MCP server in Assistant > Manage MCP Servers. GitHub and Playwright are disabled draft templates until explicitly enabled.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            integrationEditor
            ClickableDisclosure("Browse other local bridge connections", isExpanded: $showIntegrationConnections) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text(controller.connectionsStatus).font(.caption).foregroundStyle(.secondary)
                        Spacer()
                        Button("Refresh connection list") { controller.refreshConnections(inspectSelected: true) }
                            .disabled(controller.connectionsBusy || controller.mcpInspection != nil)
                    }
                    ForEach(controller.localConnections) { entry in
                        VStack(alignment: .leading, spacing: 5) {
                            HStack {
                                connectionTitle(controller.connectionLabel(entry), hint: "Select parent connection") {
                                    openConnection(entry, tools: true)
                                }
                                .disabled(!entry.readable || controller.profileBusy || controller.mcpInspection != nil)
                                Spacer()
                                Text(entry.readable ? "\(entry.total) external" : "Unavailable")
                                    .font(.caption).foregroundStyle(.secondary)
                                if let profile = controller.savedProfiles.first(where: { $0.configuration == entry.path }) {
                                    Button("Select parent") { openProfile(profile, tools: true) }
                                        .disabled(controller.profileBusy || controller.mcpInspection != nil)
                                } else if controller.isWorkspaceConnection(entry) {
                                    Button("Select parent") { openWorkspace(tools: true) }
                                        .disabled(controller.profileBusy || controller.mcpInspection != nil)
                                } else if entry.readable {
                                    Button("Import to manage") { controller.importConnection(entry.path) }
                                        .disabled(controller.profileBusy)
                                }
                            }
                            Text(entry.readable ? entry.integrationSummary : "Configuration could not be read.")
                                .font(.callout).fixedSize(horizontal: false, vertical: true)
                            ClickableDisclosure("Configuration path") {
                                Text(entry.path).font(.caption).textSelection(.enabled)
                                    .fixedSize(horizontal: false, vertical: true)
                            }.font(.caption)
                            Divider()
                        }
                    }
                    Text("These are possible parent bridges, not attached tools. Other machines and ChatGPT plugins are not imported automatically.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            Text("Configuration inspection does not start servers, connect to Studio, or prove live connectivity.")
                .font(.caption).foregroundStyle(.secondary)
        }.onAppear {
            if controller.mcpInventory == nil { controller.inspectIntegrations() }
        }.onChange(of: showIntegrationConnections) { expanded in
            if expanded { controller.refreshConnections() }
        }
    }

    private var externalIntegrations: some View {
        WorkspaceSection("Tools attached to \(controller.selectedProfile ?? "Workspace")") {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text(controller.mcpStatus).font(.caption).foregroundStyle(.secondary)
                    Spacer()
                    Button("Refresh attached tools") { controller.inspectIntegrations() }
                        .disabled(controller.mcpInspection != nil)
                }
                if let inventory = controller.mcpInventory {
                    LazyVStack(alignment: .leading, spacing: 12) {
                        ForEach(inventory.rows) { entry in
                            VStack(alignment: .leading, spacing: 5) {
                                let state = entry.displayState
                                HStack {
                                    if let name = inventory.localName(entry) {
                                        connectionTitle(name, hint: "Edit attached tool") {
                                            controller.mcpEditorName = name
                                            controller.editIntegration("load")
                                        }
                                        .disabled(controller.mcpInspection != nil || controller.profileBusy)
                                    } else {
                                        Text(entry.preset ?? "Entry \(entry.index)").font(.headline)
                                    }
                                    Spacer()
                                    Text("\(state) · \(entry.transport) · \(entry.exposure)")
                                        .font(.caption).foregroundStyle(.secondary)
                                    if let name = inventory.localName(entry) {
                                        Button("Edit") { controller.mcpEditorName = name; controller.editIntegration("load") }
                                            .disabled(controller.mcpInspection != nil || controller.profileBusy)
                                    }
                                }
                                let included = entry.allowCount.map(String.init) ?? (entry.issue == nil ? "all" : "unspecified")
                                let excluded = entry.excludeCount.map(String.init) ?? "unknown"
                                Text("Included tools: \(included). Exclusions: \(excluded). Startup timeout: \(entry.startupTimeout). Tool timeout: \(entry.toolTimeout).")
                                    .font(.caption).foregroundStyle(.secondary)
                                if entry.issue != nil {
                                    Text("Review this entry in the selected configuration.")
                                        .font(.caption).foregroundStyle(.secondary)
                                }
                            }
                        }
                    }
                }
            }.padding(6)
        }
    }

    private func integrationBinding(_ key: String) -> Binding<String> {
        Binding(get: { controller.mcpEditorFields[key] ?? "" },
                set: { controller.mcpEditorFields[key] = $0 })
    }

    private var integrationEditor: some View {
        WorkspaceSection("Edit an attached tool") {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    TextField("Integration name", text: $controller.mcpEditorName)
                    Menu("Existing entries") {
                        ForEach(controller.mcpEditorNames, id: \.self) { name in
                            Button(name) { controller.mcpEditorName = name; controller.editIntegration("load") }
                        }
                    }.disabled(controller.mcpEditorNames.isEmpty)
                }
                HStack {
                    Button("List entries") { controller.editIntegration("list") }
                    Button("Load / new") { controller.editIntegration("load") }
                }
                Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
                    GridRow {
                        Text("Transport")
                        Picker("Transport", selection: integrationBinding("transport")) {
                            Text("Stdio").tag("stdio"); Text("HTTP").tag("http")
                        }.labelsHidden()
                    }
                    ForEach([("command", "Executable"), ("args", "Arguments (JSON array)"), ("cwd", "Working directory"),
                             ("url", "HTTP endpoint"), ("bearerTokenEnvVar", "Token environment variable")], id: \.0) { field in
                        GridRow { Text(field.1); TextField(field.1, text: integrationBinding(field.0)) }
                    }
                    GridRow {
                        Text("Exposure")
                        Picker("Exposure", selection: integrationBinding("mode")) {
                            ForEach(["direct", "gateway", "catalog"], id: \.self) { Text($0).tag($0) }
                        }.labelsHidden()
                    }
                    GridRow {
                        Text("State")
                        Picker("State", selection: integrationBinding("disabled")) {
                            Text("Enabled").tag("false"); Text("Disabled").tag("true")
                        }.labelsHidden()
                    }
                    ForEach([("tools", "Allowed tools (JSON array)"), ("startupTimeoutSec", "Startup timeout (s)"),
                             ("toolTimeoutSec", "Tool timeout (s)")], id: \.0) { field in
                        GridRow { Text(field.1); TextField(field.1, text: integrationBinding(field.0)) }
                    }
                }
                Text("Local details only. Do not enter literal passwords or tokens. Existing environment/header settings are preserved. Leave optional fields blank for defaults. Saving does not launch a connection.")
                    .font(.caption).foregroundStyle(.secondary)
                HStack {
                    Button("Review & save") { controller.editIntegration("save") }
                    Button("Remove entry", role: .destructive) { controller.editIntegration("remove") }
                }
                Text(controller.mcpEditorStatus).font(.caption).foregroundStyle(.secondary)
            }.padding(6).disabled(controller.mcpInspection != nil || controller.profileBusy)
        }
    }

    private func connectionTitle(_ name: String, hint: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 6) {
                Text(name).font(.headline)
                Image(systemName: "chevron.right").font(.caption.weight(.semibold))
                    .accessibilityHidden(true)
            }
            .padding(.vertical, 4)
            .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .help(hint)
        .accessibilityHint(hint)
    }

    private func finishConnectionNavigation(tools: Bool) {
        if tools {
            if page == .integrations { controller.inspectIntegrations() }
            else { page = .integrations }
        } else { page = .bridge }
    }

    private func openWorkspace(tools: Bool = false) {
        guard !controller.profileBusy, controller.mcpInspection == nil else { return }
        controller.loadWorkspace()
        finishConnectionNavigation(tools: tools)
    }

    private func openProfile(_ profile: SavedBridgeProfile, tools: Bool = false) {
        guard !controller.profileBusy, controller.mcpInspection == nil, profile.valid else { return }
        if controller.selectedProfile != profile.name { controller.loadProfile(profile) }
        finishConnectionNavigation(tools: tools)
    }

    private func openConnection(_ entry: BridgeController.LocalConnection, tools: Bool = false) {
        guard entry.readable, !controller.profileBusy, controller.mcpInspection == nil else { return }
        if let profile = controller.savedProfiles.first(where: { $0.configuration == entry.path }) {
            openProfile(profile, tools: tools)
        } else if controller.isWorkspaceConnection(entry) {
            openWorkspace(tools: tools)
        } else {
            controller.importConnection(entry.path)
        }
    }

    private func connectionCard(_ entry: BridgeController.LocalConnection) -> some View {
        WorkspaceCard {
            VStack(alignment: .leading, spacing: 10) {
                let registered = controller.isWorkspaceConnection(entry) || controller.savedProfiles.contains(where: { $0.configuration == entry.path })
                HStack {
                    connectionTitle(controller.connectionLabel(entry), hint: registered ? "Open connection workspace" : "Import connection to manage it") {
                        openConnection(entry)
                    }
                    .disabled(!entry.readable || controller.profileBusy || controller.mcpInspection != nil)
                    Spacer()
                    Text("BRIDGE CONNECTION").font(.caption2.weight(.semibold)).foregroundStyle(.secondary)
                }
                Divider()
                HStack {
                    Text(entry.readable ? "Configuration available" : "Configuration unavailable")
                        .font(.caption).foregroundStyle(.secondary)
                    Spacer()
                    if registered {
                        Button("Manage attached tools") { openConnection(entry, tools: true) }
                            .disabled(controller.profileBusy || controller.mcpInspection != nil)
                    } else if entry.readable {
                        Button("Import") { controller.importConnection(entry.path) }.disabled(controller.profileBusy)
                    }
                }
                Text("Tunnel ID").font(.caption.weight(.medium)).foregroundStyle(.secondary)
                Text(entry.tunnel.isEmpty ? "Not configured" : entry.tunnel)
                    .font(.system(.body, design: .monospaced)).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                Divider()
                HStack {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Runtime API key").font(.caption.weight(.medium)).foregroundStyle(.secondary)
                        Text(entry.credential ? "••••••••••••••••••••" : "Not configured")
                            .font(.system(.body, design: .monospaced))
                    }
                    Spacer()
                    if entry.credential {
                        Button("Reveal key") { controller.revealConnectionKey(entry) }
                    }
                }
                Divider()
                Label("Attached tools (\(entry.total))", systemImage: "puzzlepiece.extension")
                    .font(.caption.weight(.medium)).foregroundStyle(.secondary)
                Text(entry.integrationSummary).font(.callout).fixedSize(horizontal: false, vertical: true)
                    .padding(.leading, 22)
                Text("These tools share this connection's tunnel.")
                    .font(.caption).foregroundStyle(.secondary)
                ClickableDisclosure("Configuration path") {
                    Text(entry.path).font(.caption).textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }.font(.caption)
            }.padding(4)
        }
    }

    private var profiles: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeading(title: "Bridge connections", subtitle: "Each connection is a separate local bridge that can back a ChatGPT plugin. Click its name to open its workspace. Attached tools share that bridge.")
            WorkspaceSection("Your bridge connections") {
                VStack(alignment: .leading, spacing: 12) {
                    HStack {
                        VStack(alignment: .leading, spacing: 4) {
                            connectionTitle("Workspace", hint: "Open connection workspace") { openWorkspace() }
                                .disabled(controller.profileBusy || controller.mcpInspection != nil)
                            Text(controller.selectedProfile == nil ? (controller.externalListener && !controller.active ? "External listener" : controller.status) : "Select to view status")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("Manage attached tools") { openWorkspace(tools: true) }
                            .disabled(controller.profileBusy || controller.mcpInspection != nil)
                        if controller.selectedProfile != nil {
                            Button("Select") { controller.loadWorkspace() }.disabled(controller.profileBusy)
                        } else {
                            Text("Selected").font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    ForEach(controller.savedProfiles) { profile in
                        Divider()
                        HStack {
                            VStack(alignment: .leading, spacing: 4) {
                                connectionTitle(profile.name, hint: "Open connection workspace") { openProfile(profile) }
                                    .disabled(controller.profileBusy || controller.mcpInspection != nil)
                                Text(controller.profileRunning(profile) ? controller.profileStatus(profile) : "Not running in this app")
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button("Select") { controller.loadProfile(profile) }.disabled(controller.profileBusy || controller.selectedProfile == profile.name)
                            Button("Manage attached tools") { openProfile(profile, tools: true) }
                                .disabled(controller.profileBusy || controller.mcpInspection != nil)
                            if controller.profileRunning(profile) {
                                Button("Stop") { controller.stopProfile(profile) }
                                    .disabled(controller.profileStatus(profile) == "Stopping")
                            } else {
                                Button("Start") { controller.startProfile(profile) }.buttonStyle(.borderedProminent)
                                    .disabled(controller.profileBusy)
                            }
                        }
                    }
                    if controller.savedProfiles.count > 1 {
                        Button("Start all saved connections") { controller.startAll() }
                            .disabled(controller.profileBusy || controller.savedProfiles.allSatisfy { controller.profileRunning($0) })
                    }
                    Text(controller.diagnosticMessage).font(.caption).foregroundStyle(.secondary)
                    HStack {
                        Button("Import connection…") { controller.importConnection() }.disabled(controller.profileBusy)
                        Text(controller.settingsMessage).font(.caption).foregroundStyle(.secondary)
                    }
                }.padding(4)
            }
            ClickableDisclosure("Discover or import connections", isExpanded: $showDiscoveredConnections) {
                VStack(alignment: .leading, spacing: 12) {
            HStack {
                Button("Refresh connections") { controller.refreshConnections() }.disabled(controller.connectionsBusy)
                Spacer()
            }
            Text(controller.connectionsStatus).font(.caption).foregroundStyle(.secondary)
            ForEach(controller.localConnections) { entry in
                connectionCard(entry)
            }
            Text("Local configurations only. Other computers and WSL have separate connection lists.")
                .font(.caption).foregroundStyle(.secondary)
                }
            }
            ClickableDisclosure("Advanced connection settings", isExpanded: $showConnectionSettings) {
                VStack(alignment: .leading, spacing: 18) {
            Text("Editing: \(controller.selectedProfile ?? "Workspace")").font(.headline)
            WorkspaceSection("Bridge configuration") {
                Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 12) {
                    GridRow {
                        Text("Workspace").foregroundStyle(.secondary)
                        TextField("Absolute project directory", text: $controller.project)
                        Button("Browse…") { controller.choose(\.project, directory: true) }
                    }
                    GridRow {
                        Text("Configuration").foregroundStyle(.secondary)
                        TextField("Absolute configuration path", text: $controller.configuration)
                        Button("Browse…") { controller.choose(\.configuration, directory: false) }
                    }
                    GridRow {
                        Text("Server binary").foregroundStyle(.secondary)
                        TextField("Absolute executable path", text: $controller.executable)
                        Button("Browse…") { controller.choose(\.executable, directory: false) }
                    }
                    Divider().gridCellUnsizedAxes(.horizontal)
                    Menu("Quick workspaces") {
                        Button("Bedrock for Mac") { controller.project = controller.paths.home.appendingPathComponent("bedrock-mac").path }
                        Button("mcbe-macos") { controller.project = controller.paths.home.appendingPathComponent("mcbe-macos").path }
                        Button("Bridge development") { controller.project = controller.paths.root.path }
                    }
                }.padding(8).disabled(controller.active || controller.maintenanceBusy)
            }
            WorkspaceSection("Native tunnel setup") {
                VStack(alignment: .leading, spacing: 14) {
                    HStack {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(controller.selectedProfile ?? "Workspace").font(.headline)
                            Text(controller.configuration).font(.caption).foregroundStyle(.secondary)
                                .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                        }
                        Spacer()
                        Button("Load tunnel settings") { controller.editTunnel("tunnel-load") }
                    }
                    Divider()
                    Text("1. Tunnel").font(.headline)
                    Link("Create or manage tunnel", destination: URL(string: "https://platform.openai.com/settings/organization/tunnels")!)
                    Text("Tunnel ID").font(.caption.weight(.medium)).foregroundStyle(.secondary)
                    TextField("tunnel_…", text: $controller.tunnelID).font(.system(.body, design: .monospaced))
                    Divider()
                    Text("2. Runtime authentication").font(.headline)
                    Text("Use a runtime key with Tunnels Read + Use. Never paste your key into ChatGPT.")
                        .font(.caption).foregroundStyle(.secondary)
                    Link("Create runtime key", destination: URL(string: "https://platform.openai.com/settings/organization/api-keys")!)
                    Text("New runtime API key (optional)").font(.caption.weight(.medium)).foregroundStyle(.secondary)
                    SecureField("Leave blank to reuse an existing reference", text: $controller.tunnelKey)
                    Text("Credential reference").font(.caption.weight(.medium)).foregroundStyle(.secondary)
                    TextField("env:NAME or file:absolute-path", text: $controller.tunnelReference)
                    ClickableDisclosure("Legacy authentication") {
                        Toggle("Replace legacy HTTP API key authentication with native tunnel", isOn: $controller.tunnelRemoveLegacy)
                    }
                    Divider()
                    Text("3. Review and connect").font(.headline)
                    Text(controller.tunnelStatus).font(.caption).foregroundStyle(.secondary)
                    HStack {
                        Button("Review & save tunnel") { controller.editTunnel("tunnel-save") }.buttonStyle(.borderedProminent)
                        Link("ChatGPT plugins", destination: URL(string: "https://chatgpt.com/plugins")!)
                    }
                    Text("Saving creates a separate private credential file when needed. Restart only the affected bridge to apply changes. Terminal quickstart is available in Settings.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6).disabled(controller.mcpInspection != nil || controller.profileBusy)
            }
            WorkspaceSection("Manage saved connections") {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        TextField("Profile name", text: $controller.profileName)
                        Button("Save current profile") { controller.saveProfile() }
                    }.disabled(controller.active || controller.profileBusy)
                    if controller.selectedProfile != nil {
                        Button("Select workspace") { controller.loadWorkspace() }
                            .disabled(controller.profileBusy)
                    }
                    ForEach(controller.savedProfiles) { profile in
                        HStack {
                            VStack(alignment: .leading) {
                                Text(profile.name).font(.headline)
                                Text(profile.project).font(.caption).foregroundStyle(.secondary)
                                Text(profile.configuration).font(.caption).foregroundStyle(.secondary)
                                Text(controller.profileStatus(profile)).font(.caption).foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button("Select") { controller.loadProfile(profile) }.disabled(controller.profileBusy)
                            Button("Copy start") { controller.copyProfileStart(profile) }
                            Button("Remove") { controller.removeProfile(profile) }
                                .disabled(controller.profileBusy || controller.profileRunning(profile))
                        }
                    }
                }.padding(6)
            }
            HStack(alignment: .center) {
                Text(controller.settingsMessage).font(.caption).foregroundStyle(.secondary)
                Spacer()
                Button(controller.selectedProfile == nil ? "Save workspace settings" : "Update selected profile") { controller.saveSettings() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut("s", modifiers: [.command])
                    .disabled(controller.active || controller.maintenanceBusy)
            }
            Text("The existing JSON configuration, permissions and tunnel credential reference are reused unchanged.")
                .font(.caption).foregroundStyle(.secondary)
            WorkspaceSection("Server ports") {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        Text("Development")
                        TextField("Profile default", text: $controller.developmentPort)
                            .frame(width: 150).disabled(controller.active || controller.maintenanceBusy)
                    }
                    if portArguments(controller.developmentPort) == nil {
                        Text("Use blank or a whole port number from 1024 to 65535.").font(.caption).foregroundStyle(.secondary)
                    }
                    Text("Saved launch overrides; blank uses the profile. Use the copied commands in Terminal so detection matches your settings.")
                        .font(.caption).foregroundStyle(.secondary)
                    Button("Copy development start") {
                        guard let ports = portArguments(controller.developmentPort) else { return }
                        let args = [controller.executable, "--work-dir", controller.project, "--config", controller.configuration, "--require-authentication"] + controller.tuning.arguments() + controller.transcriptAccess.arguments + ports
                        let command = args.map { "'" + $0.replacingOccurrences(of: "'", with: "'\\''") + "'" }.joined(separator: " ")
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(command, forType: .string)
                    }
                }.padding(6)
            }
                }
            }.onChange(of: showConnectionSettings) { expanded in
                if !expanded { controller.tunnelKey = "" }
            }
            Button("Manage attached tools for selected connection") { page = .integrations }
        }
        .onAppear { controller.refreshConnections() }
        .onDisappear { controller.tunnelKey = "" }
    }

    var settings: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeading(title: "Settings", subtitle: "Manage appearance and command access.")
            WorkspaceSection("Appearance") {
                Picker("Theme", selection: $appearance) {
                    ForEach(["System", "Light", "Dark"], id: \.self) { Text($0).tag($0) }
                }.pickerStyle(.segmented).padding(6)
            }
            Button("Manage workspace and server profiles") { page = .profiles }
            WorkspaceSection("Command access") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Review executable availability and configured permissions separately. The running bridge may use a different PATH or configuration.")
                        .font(.callout).foregroundStyle(.secondary)
                    HStack {
                        Picker("Target server", selection: Binding(get: { controller.commandConfiguration },
                            set: { controller.commandTarget = $0 })) {
                            ForEach(controller.commandConnectionOptions, id: \.path) { option in
                                Text(option.label).tag(option.path)
                            }
                        }
                        Button("Browse…") { controller.chooseCommandConfiguration() }
                        Button("Refresh servers") { controller.refreshConnections() }
                            .disabled(controller.connectionsBusy)
                    }.disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                    Text(controller.commandConfiguration).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                    Picker("Tool category", selection: $controller.commandCategory) {
                        Text("All tools").tag("all")
                        Text("General / performance").tag("performance")
                        Text("Essential").tag("essential")
                        Text("Build tools").tag("build")
                        Text("Roblox / Luau").tag("roblox")
                        Text("Web development").tag("web")
                    }.disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                    Picker("Also review permissions from", selection: $controller.commandCopySource) {
                        Text("None").tag("")
                        ForEach(controller.commandConnectionOptions.filter { $0.path != controller.commandConfiguration }, id: \.path) { option in
                            Text(option.label).tag(option.path)
                        }
                    }.disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                    Text("Any local server configuration can be selected. Copying access only proposes recognized, installed command names; ports, credentials and integrations are never copied.")
                        .font(.caption).foregroundStyle(.secondary)
                    HStack {
                        Button(controller.commandReviewBusy ? "Reviewing…" : "Review command access") {
                            controller.reviewCommands(profile: controller.commandCategory)
                        }.disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                        Button("Install all missing tools…") { controller.installAllMissingTools() }
                            .buttonStyle(.borderedProminent)
                            .disabled(controller.bulkInstallBlocker != nil)
                    }
                    if let blocker = controller.bulkInstallBlocker {
                        Text(blocker).font(.caption).foregroundStyle(.secondary)
                    }
                    Text("Install all reviews every supported missing package in the selected tool category. Unsupported commands need manual setup.")
                        .font(.caption).foregroundStyle(.secondary)
                    if controller.active || controller.externalListener {
                        Text("Package installation is available with confirmation. Stopping the bridge first is recommended; permission changes remain separate.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    if controller.commandPlan?.selected != nil {
                        Button("Install reviewed package…") { controller.installReviewedTools() }
                            .disabled(controller.installBlocker != nil)
                        if let blocker = controller.installBlocker {
                            Text(blocker).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    Menu("Copy tool setup") {
                        ForEach(["all", "essential", "build", "performance", "roblox", "web"], id: \.self) { profile in
                            Button(profile.capitalized) {
                                controller.copyToolSetup(profile: profile)
                            }
                        }
                        Divider()
                        Button("Compiler cache only (sccache)") { controller.copyToolSetup(profile: "performance", tools: ["sccache"]) }
                        Button("Search only (ripgrep)") { controller.copyToolSetup(profile: "essential", tools: ["rg"]) }
                        Button("CMake and Ninja only") { controller.copyToolSetup(profile: "build", tools: ["cmake", "ninja"]) }
                        Divider()
                        Button("Selected category + review target configuration") { controller.copyToolSetup(profile: controller.commandCategory, reviewAccess: true) }
                            .disabled(controller.commandPermissionBlocker != nil)
                    }.disabled(Bundle.main.url(forResource: "development_tools", withExtension: "py") == nil)
                    if !controller.commandReview.isEmpty {
                        Text(controller.commandReview)
                            .font(.callout)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    if let plan = controller.commandPlan {
                        Text("Installation profile: \(plan.profile.capitalized)").font(.headline)
                        Text(plan.packages.isEmpty ? "No mapped packages missing." : "Missing packages: " + plan.packages.joined(separator: ", "))
                            .font(.callout).textSelection(.enabled)
                        if !plan.remaining_unmapped.isEmpty {
                            Text("Manual setup may be needed: " + plan.remaining_unmapped.joined(separator: ", "))
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    if !controller.commandInventory.isEmpty {
                        HStack {
                            Button("Select available additions") {
                                controller.selectedCommands = Set(controller.commandInventory.filter(\.canGrant).prefix(64).map(\.command))
                            }
                            Button("Clear selection") { controller.selectedCommands.removeAll() }
                            Spacer()
                            Button("Approve selected (\(controller.selectedCommands.count))…") {
                                controller.approveSelectedCommands()
                            }.buttonStyle(.borderedProminent)
                                .disabled(controller.selectedCommands.isEmpty || controller.selectedCommands.count > 64 || controller.commandPermissionBlocker != nil)
                        }.disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                        if let blocker = controller.commandPermissionBlocker {
                            Text(blocker).font(.caption).foregroundStyle(.secondary)
                        }
                        HStack(spacing: 14) {
                            Text("Ready").foregroundStyle(inventoryColor(.ready))
                            Text("Missing").foregroundStyle(inventoryColor(.missing))
                            Text("Needs attention").foregroundStyle(inventoryColor(.attention))
                        }.font(.caption)
                        Table(controller.commandInventory) {
                            TableColumn("Grant") { row in
                                if row.canGrant {
                                    Toggle("Grant " + row.command, isOn: Binding(
                                        get: { controller.selectedCommands.contains(row.command) },
                                        set: { enabled in
                                            if enabled { controller.selectedCommands.insert(row.command) }
                                            else { controller.selectedCommands.remove(row.command) }
                                        })).labelsHidden()
                                        .disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                                }
                            }.width(48)
                            TableColumn("Command") { row in
                                Text(row.command).foregroundStyle(inventoryColor(row.status))
                            }
                            TableColumn("Availability") { row in
                                Text(row.availability).foregroundStyle(inventoryColor(row.status))
                            }
                            TableColumn("Configured access") { row in
                                Text(row.permission).foregroundStyle(inventoryColor(row.status))
                            }
                            TableColumn("Next action") { row in
                                if row.package != nil, let plan = controller.commandPlan {
                                    Button("Review " + (row.package ?? row.command)) {
                                        controller.reviewCommands(profile: plan.profile, tools: [row.command])
                                    }.disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                                } else {
                                    Text(row.action ?? "Review again").foregroundStyle(.secondary)
                                }
                            }
                        }
                        .frame(minHeight: 300, idealHeight: 340)
                    }
                    Text("Review and package-only installation do not grant access. Stop the target server, select installed commands, then approve locally. Start that server again to load the updated permissions.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            WorkspaceSection("First-time setup") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Configure authentication through Connections > Native tunnel setup, or use the interactive Terminal quickstart.")
                    Button("Copy Quickstart Command") {
                        func quote(_ value: String) -> String {
                            "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
                        }
                        var command = quote(controller.executable) + " quickstart"
                        if !controller.project.isEmpty { command += " --work-dir " + quote(controller.project) }
                        if !controller.configuration.isEmpty { command += " --config " + quote(controller.configuration) }
                        guard let ports = portArguments(controller.developmentPort) else { return }
                        if !ports.isEmpty { command += " " + ports.map(quote).joined(separator: " ") }
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(command, forType: .string)
                    }
                }.frame(maxWidth: .infinity, alignment: .leading).padding(6)
            }
        }
        .onAppear { controller.refreshConnections() }
    }

    private func inventoryColor(_ status: CommandInventoryStatus) -> Color {
        let rgb: (Double, Double, Double)
        switch (status, scheme == .dark) {
        case (.ready, false): rgb = (23, 101, 45)
        case (.missing, false): rgb = (161, 37, 37)
        case (.attention, false): rgb = (128, 85, 0)
        case (.ready, true): rgb = (132, 219, 153)
        case (.missing, true): rgb = (255, 146, 146)
        case (.attention, true): rgb = (244, 203, 112)
        }
        return Color(red: rgb.0 / 255, green: rgb.1 / 255, blue: rgb.2 / 255)
    }

    var performance: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeading(title: "Performance", subtitle: "Tune resources for the next launch without rewriting configuration.")
            WorkspaceSection("Launch profile") {
                VStack(alignment: .leading, spacing: 12) {
                    Toggle("Override performance settings", isOn: $controller.tuning.enabled)
                    Picker("Preset", selection: Binding(get: { controller.tuning.profile }, set: { controller.tuning.preset($0) })) {
                        Text("Lightweight").tag("lightweight")
                        Text("Balanced").tag("balanced")
                        Text("Heavy").tag("heavy")
                        Text("Custom").tag("custom")
                    }.pickerStyle(.segmented)
                    Toggle("Adaptive worker limits", isOn: $controller.tuning.adaptiveWorkers)
                    Picker("Private MCP connections", selection: $controller.tuning.deferCatalogStartup) {
                        Text("Use configuration").tag(nil as Bool?)
                        Text("At startup").tag(false as Bool?)
                        Text("On first use").tag(true as Bool?)
                    }.disabled(!controller.tuning.enabled)
                    Text("On first use starts private MCP servers when you first search, list, or call their tools.")
                        .font(.caption).foregroundStyle(.secondary)
                    Toggle("Performance telemetry", isOn: $controller.tuning.telemetry)
                    Text("Telemetry records local performance events; existing payload logging settings are unchanged.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            WorkspaceSection("Advanced limits") {
                VStack(alignment: .leading, spacing: 12) {
                    Stepper("Scan workers: \(controller.tuning.scanSlots)", value: $controller.tuning.scanSlots, in: 1...32)
                    Stepper("Batch jobs: \(controller.tuning.batchJobs)", value: $controller.tuning.batchJobs, in: 1...8)
                    Stepper("Read jobs: \(controller.tuning.readJobs)", value: $controller.tuning.readJobs, in: 1...16)
                    Divider()
                    Stepper("Literal index entries: \(controller.tuning.literalIndexFiles)", value: $controller.tuning.literalIndexFiles, in: 0...8192, step: 256)
                    Stepper("Repository index limit: \(controller.tuning.repositoryIndexMib) MiB", value: $controller.tuning.repositoryIndexMib, in: 16...1024, step: 16)
                    Stepper("Idle language servers: \(controller.tuning.lspIdleMax)", value: $controller.tuning.lspIdleMax, in: 0...4)
                    Stepper("Language-server idle time: \(controller.tuning.lspIdleSeconds)s", value: $controller.tuning.lspIdleSeconds, in: 0...300, step: 15)
                    Stepper("Output token ceiling: \(controller.tuning.maxToolOutputTokens)", value: $controller.tuning.maxToolOutputTokens, in: 1024...65536, step: 1024)
                    Text("Named presets may cap these values further. Choose Custom for explicit limits. Larger limits can increase memory and response size.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6).disabled(!controller.tuning.enabled)
            }
            Button("Restore Default Overrides") { controller.tuning = BridgeTuning() }
        }.disabled(controller.active || controller.maintenanceBusy)
    }

    var memoryDashboard: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeading(title: "Memory & conversation archive", subtitle: "Inspect local transcript policy and archive coverage without sending message bodies to a model.")
            WorkspaceSection("Transcript access for this app session") {
                VStack(alignment: .leading, spacing: 8) {
                    Picker("Next launch", selection: $controller.transcriptAccess) {
                        ForEach(TranscriptAccess.allCases) { Text($0.rawValue).tag($0) }
                    }
                    Text("Enabling access allows authenticated bridge clients to explicitly retrieve archived conversation text. The override is not saved, does not edit configuration, and resets when project, executable or configuration changes. Persistent memory must also be enabled. Stop and restart through the app to apply.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6).disabled(controller.active || controller.maintenanceBusy || controller.memoryBusy)
            }
            WorkspaceSection("Optional capture-helper comparison") {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        TextField("Capture helper configuration path", text: $controller.captureConfiguration)
                        Button("Choose…") { controller.choose(\.captureConfiguration, directory: false) }
                    }
                    Text("Uses the selected project and executable for both checks. This separate path is never used to launch the server.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            HStack {
                Button("Inspect Memory") { controller.inspectMemory() }
                    .buttonStyle(.borderedProminent)
                    .disabled(controller.memoryBusy || controller.maintenanceBusy)
                if controller.memoryBusy { ProgressView().controlSize(.small) }
            }
            Text(controller.memoryStatus).foregroundStyle(.secondary)
            if let report = controller.memoryHealth {
                HStack(alignment: .top, spacing: InterfaceMetrics.cardInset) {
                    MetricTile(title: "Transcript records", value: report.transcriptRecords.map(String.init) ?? "Not inspected")
                    MetricTile(title: "Conversations", value: report.conversations.map(String.init) ?? "Not inspected")
                }
                WorkspaceSection("Selected configuration") {
                    Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 10) {
                        GridRow { Text("Persistent memory"); Text(report.persistentMemoryEnabled ? "Enabled" : "Disabled") }
                        GridRow { Text("Transcript opt-in"); Text(report.transcriptsEnabled ? "Enabled" : "Disabled") }
                        GridRow { Text("Transcript recall policy"); Text(report.recallAllowed ? "Allowed" : "Disabled") }
                        if let archiveAllowed = report.archiveRecallAllowed {
                            GridRow { Text("Note archive access"); Text(archiveAllowed ? "Allowed" : "Disabled") }
                        }
                        GridRow { Text("Archive"); Text(report.archive.exists ? "Present" : "Not created") }
                    }.padding(6)
                }
                if let working = report.working {
                    WorkspaceSection("Working memory") {
                        VStack(alignment: .leading, spacing: 8) {
                            Text("Quota: " + ByteCountFormatter.string(fromByteCount: working.quotaBytes, countStyle: .binary))
                            if report.persistentMemoryEnabled, let payload = working.payloadBytes {
                                Text("Note payload: " + ByteCountFormatter.string(fromByteCount: payload, countStyle: .binary))
                                if working.quotaBytes > 0 { ProgressView(value: min(1, Double(payload) / Double(working.quotaBytes))) }
                                if payload > working.quotaBytes { Text("Working notes exceed the configured quota.").foregroundStyle(.orange) }
                                Text("Recoverable notes: " + (working.recoverableNotes.map(String.init) ?? "Not inspected"))
                                Text("Saved plan: " + (working.hasPlan.map { $0 ? "Present" : "Absent" } ?? "Not inspected"))
                                Text("Continuation checkpoint: " + (working.hasHandoff.map { $0 ? "Present" : "Absent" } ?? "Not inspected"))
                            } else {
                                Text("Working state not inspected or unavailable.").foregroundStyle(.secondary)
                            }
                            Text("Key and value bytes only; the saved plan and handoff have separate limits.")
                                .font(.caption).foregroundStyle(.secondary)
                        }.frame(maxWidth: .infinity, alignment: .leading).padding(6)
                    }
                }
                WorkspaceSection("Archived records") {
                    Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 10) {
                        GridRow { Text("Browser-origin records"); Text(report.browserRecords.map(String.init) ?? "Not inspected") }
                        GridRow { Text("Browser conversations"); Text(report.browserConversations.map(String.init) ?? "Not inspected") }
                        GridRow { Text("Distinct observed message IDs"); Text(report.browserMessageIds.map(String.init) ?? "Not inspected") }
                        GridRow { Text("IDs with multiple revisions"); Text(report.browserEditedIds.map(String.init) ?? "Not inspected") }
                        GridRow { Text("Unrecognized record IDs"); Text(report.browserUnrecognizedRecords.map(String.init) ?? "Not inspected") }
                    }.padding(6)
                }
                if let capacity = controller.captureMemoryHealth ?? controller.memoryHealth,
                   let quota = capacity.archiveQuotaBytes {
                    WorkspaceSection(controller.captureMemoryHealth == nil ? "Main archive capacity" : "Capture-helper archive capacity") {
                        VStack(alignment: .leading, spacing: 8) {
                            Text("Quota: " + ByteCountFormatter.string(fromByteCount: quota, countStyle: .binary))
                            if let bytes = capacity.databaseBytes, let reuse = capacity.reusablePageBytes {
                                Text("Database: " + ByteCountFormatter.string(fromByteCount: bytes, countStyle: .binary))
                                if quota > 0 { ProgressView(value: min(1, Double(bytes) / Double(quota))) }
                                Text("Reusable pages: " + ByteCountFormatter.string(fromByteCount: reuse, countStyle: .binary))
                                if capacity.overQuota == true { Text("Existing database exceeds the configured quota.").foregroundStyle(.orange) }
                            } else {
                                Text("Page usage not inspected.").foregroundStyle(.secondary)
                            }
                            Text("These are SQLite main-database pages, not remaining message-text capacity. Other databases and journals are excluded.")
                                .font(.caption).foregroundStyle(.secondary)
                        }.frame(maxWidth: .infinity, alignment: .leading).padding(6)
                    }
                }
                Text(report.archive.directory).font(.caption.monospaced()).textSelection(.enabled)
                Button("Reveal Archive in Finder") {
                    NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: report.archive.directory)
                }.disabled(!report.archive.exists)
                if !report.recallAllowed {
                    Text("To opt in, select Enable for this launch above or enable memory.transcriptsEnabled in the selected configuration. Persistent memory and the archive quota must also be enabled.")
                        .foregroundStyle(.secondary)
                }
            }
            if let capture = controller.captureMemoryHealth {
                WorkspaceSection("Capture-helper archive") {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(capture.recallAllowed ? "Capture configuration: transcript access allowed" : "Capture configuration: transcript access disabled")
                        Text("Browser records: " + (capture.browserRecords.map(String.init) ?? "Not inspected"))
                        Text("Distinct observed IDs: " + (capture.browserMessageIds.map(String.init) ?? "Not inspected"))
                        Text("IDs with multiple revisions: " + (capture.browserEditedIds.map(String.init) ?? "Not inspected"))
                        Text(capture.archive.directory).font(.caption.monospaced()).textSelection(.enabled)
                        if let report = controller.memoryHealth, report.archive.directory == capture.archive.directory {
                            Text(capture.recallAllowed && !report.recallAllowed ? "Both configurations use this archive. Main recall is disabled." : "Both configurations use this archive.")
                                .foregroundStyle(.secondary)
                        } else {
                            Button("Reveal Capture Archive in Finder") {
                                NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: capture.archive.directory)
                            }.disabled(!capture.archive.exists)
                            if controller.memoryHealth != nil {
                                Text("The main bridge points to a different archive.").foregroundStyle(.secondary)
                            }
                        }
                    }.frame(maxWidth: .infinity, alignment: .leading).padding(6)
                }
            } else if !controller.captureConfiguration.isEmpty && controller.memoryHealth != nil {
                Text("Capture-helper comparison unavailable. Verify its configuration path.").foregroundStyle(.secondary)
            }
            WorkspaceSection("Local recall check") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Test whether historical evidence fits a new conversation's input. The query is passed through a local pipe, not saved or sent to a model.")
                        .font(.caption).foregroundStyle(.secondary)
                    TextField("Enter a historical topic or identifier", text: $controller.probeQuery)
                    Picker("Context budget", selection: $controller.probeBudget) {
                        Text("4 KiB").tag(4096)
                        Text("8 KiB").tag(8192)
                        Text("32 KiB").tag(32768)
                    }.pickerStyle(.segmented)
                    Picker("Semantic fallback (this check)", selection: $controller.probeSemanticAccess) {
                        Text("Configured").tag(TranscriptAccess.configured)
                        Text("Enabled").tag(TranscriptAccess.enabled)
                        Text("Disabled").tag(TranscriptAccess.disabled)
                    }
                    Text("Optional local model; existing index only, bounded scan. Requires transcript access and sufficient context budget.").font(.caption).foregroundStyle(.secondary)
                    HStack {
                        Button("Check recall") { controller.probeMemory() }.buttonStyle(.borderedProminent)
                            .disabled(controller.probeBusy || controller.memoryBusy || controller.maintenanceBusy || controller.probeQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || controller.probeQuery.utf8.count > 1024)
                        Button("Clear") { controller.probeQuery = "" }
                        if controller.probeBusy { ProgressView().controlSize(.small) }
                    }
                    Text(controller.probeStatus).font(.caption).foregroundStyle(.secondary)
                    if let probe = controller.probeReport {
                        Text(probe.projectMemoryInPreview ? "Historical evidence included" : "No historical evidence included")
                        ProgressView(value: Double(probe.encodedInputBytes) / Double(probe.contextBytes))
                        Text("\(probe.encodedInputBytes) of \(probe.contextBytes) encoded input bytes")
                            .font(.caption.monospacedDigit())
                        if let counts = probe.evidenceCounts {
                            Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 4) {
                                GridRow { Text("Transcript matches"); Text(String(counts.transcriptMatches)) }
                                if let terminology = counts.terminologyMatches {
                                    GridRow { Text("Terminology fallback (subset)"); Text(String(terminology)) }
                                }
                                if let semantic = counts.semanticMatches {
                                    GridRow { Text("Semantic fallback (subset)"); Text(String(semantic)) }
                                }
                                GridRow { Text("Task matches"); Text(String(counts.taskMatches)) }
                                GridRow { Text("Checkpoint history"); Text(String(counts.historyMatches)) }
                                GridRow { Text("Archive notes"); Text(String(counts.archiveNotes)) }
                            }.font(.caption)
                            if probe.evidenceScope == "transcript" {
                                Text("Transcript-only search; other evidence lanes were not included.").font(.caption).foregroundStyle(.secondary)
                            }
                            if probe.stemStatus == "unavailable" {
                                Text("Word-form index unavailable. Other historical evidence was retained; some inflected-word matches may be missing.")
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                            if probe.semanticScanScope == "recent_and_lexical_candidates", let older = probe.semanticOlderCandidateChunks {
                                Text("Partial semantic coverage: recent index plus \(older) older candidate chunks scored. Older evidence may still be missing.").font(.caption).foregroundStyle(.secondary)
                            } else if probe.semanticScanScope == "recent_index_window" {
                                Text("Partial semantic coverage: recent index only. Use explicit recall for older evidence.").font(.caption).foregroundStyle(.secondary)
                            }
                        }
                    }
                }.frame(maxWidth: .infinity, alignment: .leading).padding(6)
            }
            Text("Records can include edits. A local count is not a server-side history total. Complete ChatGPT history and perfect recall cannot be verified from this archive.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    var diagnostics: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeading(title: "Diagnostics", subtitle: "Validate effective local configuration and security readiness.")
            HStack {
                Button("Validate Configuration") { controller.validate() }
                    .buttonStyle(.borderedProminent).disabled(controller.active || controller.maintenanceBusy)
                if controller.maintenanceBusy { ProgressView().controlSize(.small) }
            }
            Text(controller.diagnosticMessage).foregroundStyle(.secondary)
            if let report = controller.report {
                WorkspaceSection("Effective server configuration") {
                    Grid(alignment: .leading, horizontalSpacing: 24, verticalSpacing: 10) {
                        GridRow { Text("Bridge version"); Text(report.version) }
                        GridRow { Text("Platform"); Text("\(report.platform) / \(report.arch)") }
                        GridRow { Text("Native tools"); Text("\(report.nativeTools)") }
                        GridRow { Text("Port"); Text("\(report.port)") }
                        GridRow { Text("Authentication"); Text(report.tunnelConfigured ? "Native tunnel" : report.bearerConfigured ? "Bearer configured" : "Not configured") }
                        GridRow { Text("Execution mode"); Text(report.executionMode) }
                        GridRow { Text("Allowed commands"); Text("\(report.allowedCommands)") }
                        GridRow { Text("Read-only reference folders"); Text(report.readOnlyRootCount.map(String.init) ?? "Unsupported by bridge") }
                        GridRow { Text("Profile"); Text(report.profile) }
                        GridRow { Text("Scan / batch / read"); Text("\(report.scanSlots) / \(report.batchJobs) / \(report.readJobs)") }
                        if let deferred = report.deferCatalogStartup {
                            GridRow { Text("Private MCP connections"); Text(deferred ? "On first use" : "At startup") }
                        }
                        GridRow { Text("Literal cache entries"); Text("\(report.literalIndexFiles)") }
                        GridRow { Text("Repository index budget"); Text("\(report.repositoryIndexMib) MiB") }
                        GridRow { Text("Output ceiling"); Text(report.maxToolOutputTokens.map(String.init) ?? "Server default") }
                        GridRow { Text("Transcript access"); Text(report.transcriptAccess.map { $0 ? "Enabled" : "Disabled" } ?? "Unknown") }
                        GridRow { Text("Automatic semantic fallback"); Text(report.automaticSemanticRecall.map { $0 ? "Enabled" : "Disabled" } ?? "Unknown") }
                    }.padding(6)
                }
            }
            Text("Validation does not launch a tunnel, contact ChatGPT, or prove remote connectivity. No tokens or credential paths are displayed.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }
}

@main
struct CodexFreeApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    var body: some Scene {
        Window("Codex Free Plus", id: "main") {
            MainView(controller: BridgeController.shared)
        }
        .defaultSize(width: 1000, height: 700)
        .windowStyle(.titleBar)
    }
}
