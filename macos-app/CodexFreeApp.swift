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
            commandReview = ""; commandInventory = []; commandPlan = nil
            mcpInventory = nil; mcpConfigurationGeneration = UUID()
            mcpStatus = "Inspect the selected configuration on demand."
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
    @Published private(set) var mcpInventory: MCPInventory?
    @Published private(set) var mcpStatus = "Inspect the selected configuration on demand."
    @Published private(set) var mcpInspection: UUID?
    private var mcpConfigurationGeneration = UUID()
    @Published private(set) var active = false
    @Published private(set) var externalListener = false
    @Published var developmentPort = UserDefaults.standard.string(forKey: "plusDevelopmentPort") ?? "" {
        didSet { if portArguments(developmentPort) != nil { UserDefaults.standard.set(developmentPort, forKey: "plusDevelopmentPort") } }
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
        commandReview = ""
        commandInventory = []
        commandPlan = nil
        externalListener = false
        syncSelectedRun()
        diagnosticMessage = active ? "Selected a running managed server." : "Profile changed; validate before starting."
        invalidateMemory()
        persistPaths(executable: executable)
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
        let defaults = UserDefaults.standard
        defaults.set(project, forKey: "projectPath")
        defaults.set(configuration, forKey: "configurationPath")
        defaults.set(binary, forKey: "executablePath")
        defaults.set(captureConfiguration, forKey: "captureConfigurationPath")
        settingsMessage = "Workspace preferences saved for the next launch."
    }

    func saveSettings() {
        guard !active, !maintenanceBusy else { return }
        guard [project, configuration, executable].allSatisfy({ $0.hasPrefix("/") && !$0.contains("\0") }) else {
            settingsMessage = "Enter absolute paths before saving."
            return
        }
        persistPaths(executable: executable)
    }

    func inspectIntegrations() {
        guard mcpInspection == nil, configuration.hasPrefix("/"),
              let helper = Bundle.main.url(forResource: "development_tools", withExtension: "py") else { return }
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
                    "--config", selected, "--mcp-inventory"], cwd: home, environment: env,
                    retainedOutputLimit: 65_536), result.status == 0 else { return nil as MCPInventory? }
                return MCPInventory.parse(result.text)
            }.value
            guard mcpInspection == request else { return }
            mcpInspection = nil
            guard mcpConfigurationGeneration == generation else { return }
            mcpInventory = inventory
            if let inventory, inventory.issue == nil {
                mcpStatus = inventory.truncated ? "Showing \(inventory.rows.count) of \(inventory.total) entries." :
                    "\(inventory.total) explicitly configured entries."
            } else {
                mcpStatus = "Could not inspect the selected integration configuration."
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
            guard !active, !externalListener, configuration.hasPrefix("/"), !configuration.contains("\0"),
                  FileManager.default.isReadableFile(atPath: configuration) else {
                commandReview = "Stop the relevant bridge and choose an existing configuration first."
                return
            }
            command += " --config " + quote(configuration)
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
        // A fresh complete performance-profile plan, not the last targeted row.
        // The exact packages still require native confirmation and revalidation.
        reviewCommands(confirmBulk: true)
    }

    func reviewCommands(profile: String = "performance", tools: [String] = [], expected: BrewProvisionPlan? = nil,
                        confirmBulk: Bool = false) {
        guard !commandReviewBusy, !maintenanceBusy else { return }
        let selected = configuration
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
        commandReview = "Inspecting the selected configuration and launch PATH…"
        let home = paths.home
        let toolArgs = tools.flatMap { ["--tool", $0] }
        let reviewArgs = ["python3", "-I", "-B", helper.path, "--config", selected, "--review-profile", profile] + toolArgs
        let provisionArgs = ["python3", "-I", "-B", helper.path, "--provision", profile] + toolArgs
        Task {
            let snapshot = await Task.detached(priority: .utility) {
                let report = try? runUtility("/usr/bin/env", arguments: reviewArgs, cwd: home, environment: env)
                return report.flatMap { $0.status == 0 ? CommandReviewSnapshot.parse($0.text) : nil }
            }.value
            defer { commandReviewBusy = false }
            guard self.configuration == selected else {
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
            guard expected != nil || (confirmBulk && profile == "performance" && tools.isEmpty && plan.selected == nil) else {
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
                  !maintenanceBusy, configuration == selected else { return }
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
            guard self.configuration == selected else {
                commandReview = installed.1 + " Configuration selection changed; review again."
                return
            }
            if let updated = await Task.detached(priority: .utility, operation: {
                try? runUtility("/usr/bin/env",
                    arguments: ["python3", "-I", "-B", helper.path, "--config", selected, "--review-profile", profile],
                    cwd: home, environment: env)
            }).value, updated.status == 0, self.configuration == selected,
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
    case bridge = "Workspace", integrations = "Integrations", performance = "Performance", memory = "Memory", storage = "Storage", diagnostics = "Diagnostics", settings = "Settings"
    var id: String { rawValue }
    var symbol: String {
        switch self {
        case .bridge: return "point.3.connected.trianglepath.dotted"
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
    @State private var page: Page = .bridge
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
                        Text(item.rawValue).fontWeight(page == item ? .semibold : .regular)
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
                    Label(controller.selectedProfile ?? "Workspace",
                          systemImage: controller.active ? "circle.fill" : "circle")
                        .lineLimit(1)
                        .font(.callout).foregroundStyle(.secondary)
                    Spacer()
                    Button { controller.start() } label: { Label("Start development", systemImage: "play.fill") }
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
                            Label("Roblox & MCP integrations", systemImage: "puzzlepiece.extension")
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
            PageHeading(title: "MCP integrations", subtitle: "Inspect external servers for the selected bridge profile.")
            WorkspaceSection("Selected bridge profile") {
                VStack(alignment: .leading, spacing: 8) {
                    Text(controller.configuration).font(.caption).foregroundStyle(.secondary)
                        .textSelection(.enabled)
                    HStack {
                        Menu(controller.selectedProfile ?? "Workspace") {
                            if controller.selectedProfile != nil {
                                Button("Workspace") { controller.loadWorkspace(); controller.inspectIntegrations() }
                            }
                            ForEach(controller.savedProfiles) { profile in
                                Button(profile.name) { controller.loadProfile(profile); controller.inspectIntegrations() }
                            }
                        }.disabled(controller.profileBusy || controller.mcpInspection != nil || controller.savedProfiles.isEmpty)
                        Button("Manage profiles") { page = .settings }
                    }
                    Text("Select your saved Roblox profile to inspect its configuration automatically. Selecting a profile does not start or stop a server.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            WorkspaceSection("Roblox Studio") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Open Roblox Studio and enable its MCP server. The Roblox_Studio preset uses the StudioMCP executable with direct tool exposure.")
                        .font(.callout).foregroundStyle(.secondary)
                    Button("Copy Roblox configuration example") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString("""
                        {"mcpServers":{"Roblox_Studio":{"command":"/Applications/RobloxStudio.app/Contents/MacOS/StudioMCP","mode":"direct"}}}
                        """, forType: .string)
                    }
                    Text("Merge only the Roblox entry into the existing mcpServers object. Do not replace your configuration. Changes require restarting the relevant bridge and refreshing the client tool inventory.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            externalIntegrations
            Text("Configuration inspection does not start servers, connect to Studio, or prove live connectivity.")
                .font(.caption).foregroundStyle(.secondary)
        }.onAppear {
            if controller.mcpInventory == nil { controller.inspectIntegrations() }
        }
    }

    private var externalIntegrations: some View {
        WorkspaceSection("External MCP integrations") {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text(controller.mcpStatus).font(.caption).foregroundStyle(.secondary)
                    Spacer()
                    Button("Inspect configurations") { controller.inspectIntegrations() }
                        .disabled(controller.mcpInspection != nil)
                }
                if let inventory = controller.mcpInventory {
                    LazyVStack(alignment: .leading, spacing: 12) {
                        ForEach(inventory.rows) { entry in
                            VStack(alignment: .leading, spacing: 5) {
                                let state = entry.displayState
                                Text("\(entry.preset ?? "Entry \(entry.index)") · \(state) · \(entry.transport) · \(entry.exposure)")
                                    .font(.callout.weight(.medium))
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

    var settings: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeading(title: "Workspace settings", subtitle: "Manage local paths and appearance.")
            WorkspaceSection("Appearance") {
                Picker("Theme", selection: $appearance) {
                    ForEach(["System", "Light", "Dark"], id: \.self) { Text($0).tag($0) }
                }.pickerStyle(.segmented).padding(6)
            }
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
            WorkspaceSection("Saved server profiles") {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        TextField("Profile name", text: $controller.profileName)
                        Button("Save current profile") { controller.saveProfile() }
                    }.disabled(controller.active || controller.profileBusy)
                    if controller.savedProfiles.count > 1 {
                        Button("Start all saved profiles") { controller.startAll() }
                            .disabled(controller.profileBusy || controller.savedProfiles.allSatisfy { controller.profileRunning($0) })
                    }
                    if controller.selectedProfile != nil {
                        Button("Select workspace") { controller.loadWorkspace() }
                            .disabled(controller.profileBusy)
                    }
                    ForEach(controller.savedProfiles) { profile in
                        HStack {
                            VStack(alignment: .leading) {
                                Text(profile.name).font(.headline)
                                Text(profile.project).font(.caption).foregroundStyle(.secondary)
                                Text(controller.profileStatus(profile)).font(.caption).foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button("Select") { controller.loadProfile(profile) }.disabled(controller.profileBusy)
                            if controller.profileRunning(profile) {
                                Button("Stop") { controller.stopProfile(profile) }
                                    .disabled(controller.profileStatus(profile) == "Stopping")
                            } else {
                                Button("Start") { controller.startProfile(profile) }.disabled(controller.profileBusy)
                            }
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
                Button("Save settings") { controller.saveSettings() }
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
            Button("Manage MCP integrations") { page = .integrations }
            WorkspaceSection("Command access") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Review executable availability and configured permissions separately. The running bridge may use a different PATH or configuration.")
                        .font(.callout).foregroundStyle(.secondary)
                    HStack {
                        Button(controller.commandReviewBusy ? "Reviewing…" : "Review command access") {
                            controller.reviewCommands()
                        }.disabled(controller.commandReviewBusy || controller.maintenanceBusy)
                        Button("Install all missing tools…") { controller.installAllMissingTools() }
                            .buttonStyle(.borderedProminent)
                            .disabled(controller.bulkInstallBlocker != nil)
                    }
                    if let blocker = controller.bulkInstallBlocker {
                        Text(blocker).font(.caption).foregroundStyle(.secondary)
                    }
                    Text("Install all reviews every supported missing package in the performance profile. Unsupported commands need manual setup.")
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
                        ForEach(["essential", "build", "performance"], id: \.self) { profile in
                            Button(profile.capitalized) {
                                controller.copyToolSetup(profile: profile)
                            }
                        }
                        Divider()
                        Button("Compiler cache only (sccache)") { controller.copyToolSetup(profile: "performance", tools: ["sccache"]) }
                        Button("Search only (ripgrep)") { controller.copyToolSetup(profile: "essential", tools: ["rg"]) }
                        Button("CMake and Ninja only") { controller.copyToolSetup(profile: "build", tools: ["cmake", "ninja"]) }
                        Divider()
                        Button("Performance + review selected configuration") { controller.copyToolSetup(profile: "performance", reviewAccess: true) }
                            .disabled(controller.active || controller.externalListener)
                        Button("Review build tools") { controller.reviewCommands(profile: "build") }
                            .disabled(controller.commandReviewBusy || controller.maintenanceBusy)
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
                        HStack(spacing: 14) {
                            Text("Ready").foregroundStyle(inventoryColor(.ready))
                            Text("Missing").foregroundStyle(inventoryColor(.missing))
                            Text("Needs attention").foregroundStyle(inventoryColor(.attention))
                        }.font(.caption)
                        Table(controller.commandInventory) {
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
                    Text("Review and confirmed package-only installation work while a bridge is running. Stopping first is recommended. Permission updates require a stopped bridge and a separate local terminal review via Copy tool setup.")
                        .font(.caption).foregroundStyle(.secondary)
                }.padding(6)
            }
            WorkspaceSection("First-time setup") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Choose a project, then run the bridge's interactive quickstart in Terminal to configure authentication.")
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
