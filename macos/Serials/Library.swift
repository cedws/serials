import AppKit
import Observation

@MainActor @Observable
final class CommandJob {
    private(set) var process: Process?
    private(set) var output: URL?
    private(set) var cancelled = false

    var isRunning: Bool { process?.isRunning == true }

    func cancel() {
        cancelled = true
        if let process, process.isRunning {
            let pid = process.processIdentifier
            if getpgid(pid) == pid {
                kill(-pid, SIGTERM)
            } else {
                process.terminate()
            }
        }
    }

    func run(
        _ executable: URL, _ arguments: [String],
        environment: [String: String] = [:]
    ) async throws -> Data {
        guard process == nil else {
            throw ManagerError(message: "This operation is already running.")
        }
        cancelled = false
        let log = FileManager.default.temporaryDirectory
            .appending(path: "serials-\(UUID().uuidString).log")
        FileManager.default.createFile(atPath: log.path, contents: nil)
        let errors = log.appendingPathExtension("stderr")
        FileManager.default.createFile(atPath: errors.path, contents: nil)
        let writer = try FileHandle(forWritingTo: log)
        let errorWriter = try FileHandle(forWritingTo: errors)
        let task = Process()
        task.executableURL = executable
        task.arguments = arguments
        task.environment = ProcessInfo.processInfo.environment
            .merging(environment) { _, value in value }
        task.standardOutput = writer
        task.standardError = errorWriter
        task.standardInput = FileHandle.nullDevice
        output = log
        process = task
        return try await withCheckedThrowingContinuation { continuation in
            task.terminationHandler = { task in
                Task { @MainActor in
                    try? writer.close()
                    try? errorWriter.close()
                    let data = (try? Data(contentsOf: log)) ?? Data()
                    let diagnostics = (try? Data(contentsOf: errors)) ?? Data()
                    self.process = nil
                    try? FileManager.default.removeItem(at: log)
                    try? FileManager.default.removeItem(at: errors)
                    if self.cancelled {
                        continuation.resume(throwing: CancellationError())
                    } else if task.terminationStatus == 0 {
                        continuation.resume(returning: data)
                    } else {
                        let text = String(
                            decoding: data + diagnostics, as: UTF8.self)
                        continuation.resume(
                            throwing: ManagerError(
                                message: String(text.suffix(6000))
                            ))
                    }
                }
            }
            do {
                try task.run()
            } catch {
                process = nil
                try? writer.close()
                try? errorWriter.close()
                try? FileManager.default.removeItem(at: log)
                try? FileManager.default.removeItem(at: errors)
                continuation.resume(throwing: error)
            }
        }
    }
}

@MainActor @Observable
final class Library {
    var machines: [Machine] = []
    var selected: String?
    var error: String?
    var creating = false
    var running: [String: RunningState] = [:]
    var starting: Set<String> = []
    let resources: URL
    let runtime: Runtime
    let directory: URL
    private var sessions: [String: CommandJob] = [:]

    var host: URL { resources.appending(path: "serials-host") }
    var media: URL { resources.appending(path: "iso") }
    var busy: Bool {
        !running.isEmpty || !sessions.isEmpty || creating
    }

    init(resources: URL, runtime: Runtime) {
        self.resources = resources
        self.runtime = runtime
        directory = URL(filePath: runtime.assets).appending(path: "machines")
        reload()
    }

    func folder(_ machine: Machine) -> URL {
        directory.appending(path: machine.id)
    }

    func config(_ machine: Machine) -> URL {
        folder(machine).appending(path: "machine.json")
    }

    func reload() {
        do {
            try FileManager.default.createDirectory(
                at: directory, withIntermediateDirectories: true
            )
            let folders = try FileManager.default.contentsOfDirectory(
                at: directory, includingPropertiesForKeys: nil
            )
            var loaded: [Machine] = []
            for folder in folders {
                let file = folder.appending(path: "machine.json")
                guard FileManager.default.fileExists(atPath: file.path)
                else { continue }
                let machine = try JSONDecoder().decode(
                    Machine.self, from: Data(contentsOf: file)
                )
                guard machine.id == folder.lastPathComponent else {
                    throw ManagerError(message: "Invalid machine directory.")
                }
                loaded.append(machine)
            }
            machines = loaded.sorted {
                $0.name.localizedStandardCompare($1.name) == .orderedAscending
            }
            if selected == nil { selected = machines.first?.id }
        } catch {
            self.error = error.localizedDescription
        }
    }

    func isActive(_ machine: Machine) -> Bool {
        running[machine.id] != nil || sessions[machine.id] != nil
    }

    func save(_ machine: Machine) throws {
        guard !isActive(machine) else {
            throw ManagerError(message: "Shut down before changing devices.")
        }
        if let message = machine.validation {
            throw ManagerError(message: message)
        }
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        try encoder.encode(machine).write(to: config(machine), options: .atomic)
        reload()
    }

    func create(_ draft: Machine, job: CommandJob) async throws {
        if let message = draft.validation {
            throw ManagerError(message: message)
        }
        let folder = folder(draft)
        guard !FileManager.default.fileExists(atPath: folder.path) else {
            throw ManagerError(
                message: "This machine directory already exists.")
        }
        try FileManager.default.createDirectory(
            at: folder, withIntermediateDirectories: true
        )
        do {
            let pending = folder.appending(path: "draft.json")
            try JSONEncoder().encode(draft).write(to: pending, options: .atomic)
            _ = try await job.run(
                host, ["machine", "create", pending.path, resources.path])
            try FileManager.default.moveItem(at: pending, to: config(draft))
        } catch {
            _ = try? await CommandJob().run(
                host, ["machine", "remove", config(draft).path, resources.path])
            try? FileManager.default.trashItem(
                at: folder, resultingItemURL: nil)
            throw error
        }
        reload()
        selected = draft.id
    }

    func refresh() async {
        for machine in machines where !starting.contains(machine.id) {
            do {
                let job = CommandJob()
                let data = try await job.run(
                    host, ["machine", "status", config(machine).path]
                )
                let state = try JSONDecoder().decode(
                    RunningState?.self, from: data
                )
                running[machine.id] = state
            } catch {
                self.error = error.localizedDescription
                return
            }
        }
    }

    func start(_ machine: Machine) {
        guard !isActive(machine) else {
            openDisplay(machine)
            return
        }
        if let message = machine.validation {
            error = message
            return
        }
        let job = CommandJob()
        sessions[machine.id] = job
        starting.insert(machine.id)
        Task {
            do {
                async let execution = job.run(
                    host,
                    [
                        "machine", "start", config(machine).path,
                        resources.path,
                    ])
                try await Task.sleep(for: .milliseconds(400))
                starting.remove(machine.id)
                await refresh()
                _ = try await execution
            } catch {
                self.error = error.localizedDescription
            }
            starting.remove(machine.id)
            running.removeValue(forKey: machine.id)
            sessions.removeValue(forKey: machine.id)
            reload()
        }
    }

    func openDisplay(_ machine: Machine) {
        guard let state = running[machine.id],
            let app = NSRunningApplication(processIdentifier: state.pid),
            app.bundleURL?.standardizedFileURL
                == resources.appending(
                    path: "Serials.app"
                ).standardizedFileURL
        else {
            error = "The guest display is still opening. Try again shortly."
            return
        }
        app.unhide()
        kill(state.pid, SIGWINCH)
        app.activate(options: [.activateAllWindows])
    }

    /// Presses Windows' ACPI power button: the VMM raises the button's
    /// interrupt on SIGUSR1 and Windows shuts down as it would for a real
    /// one, with no account or password.
    func shutdown(_ machine: Machine) {
        guard let pid = running[machine.id]?.pid,
            let app = NSRunningApplication(processIdentifier: pid),
            app.bundleURL?.standardizedFileURL
                == resources.appending(
                    path: "Serials.app"
                ).standardizedFileURL
        else {
            error = "The guest display is still opening. Try again shortly."
            return
        }
        kill(pid, SIGUSR1)
    }

    func forceStop(_ machine: Machine) {
        guard let pid = running[machine.id]?.pid,
            let app = NSRunningApplication(processIdentifier: pid),
            app.bundleURL?.standardizedFileURL
                == resources.appending(
                    path: "Serials.app"
                ).standardizedFileURL
        else { return }
        app.forceTerminate()
    }

    func remove(_ machine: Machine) {
        guard !isActive(machine) else { return }
        Task {
            do {
                // The disk and TPM state live in the sandbox's VM store, out
                // of reach of the Bin: deleting them is permanent.
                _ = try await CommandJob().run(
                    host,
                    ["machine", "remove", config(machine).path, resources.path]
                )
                try FileManager.default.trashItem(
                    at: folder(machine), resultingItemURL: nil
                )
                if selected == machine.id { selected = nil }
                reload()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
