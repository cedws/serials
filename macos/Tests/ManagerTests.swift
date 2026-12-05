import Foundation

@main
struct ManagerTests {
    @MainActor static func main() async throws {
        let machine = Machine()
        let bytes = try JSONEncoder().encode(machine)
        let object =
            try JSONSerialization.jsonObject(with: bytes)
            as! [String: Any]
        precondition(object["memoryGiB"] as? Int == 8)
        precondition(object["diskGiB"] as? Int == 128)
        precondition(object["commandAsWindows"] as? Bool == true)
        let roundTrip = try JSONDecoder().decode(Machine.self, from: bytes)
        precondition(roundTrip == machine)
        // Fields from older versions of the file are ignored.
        var extra = object
        extra["display"] = "virtio"
        extra["nested"] = true
        let decoded = try JSONDecoder().decode(
            Machine.self,
            from: JSONSerialization.data(withJSONObject: extra))
        precondition(decoded == machine)
        var invalid = machine
        invalid.name = "   "
        precondition(invalid.validation != nil)
        invalid = machine
        invalid.cpus = 9
        precondition(invalid.validation != nil)
        invalid = machine
        invalid.diskGiB = 32
        precondition(invalid.validation != nil)
        let job = CommandJob()
        let data = try await job.run(
            URL(filePath: "/usr/bin/printf"), ["hello"])
        precondition(String(decoding: data, as: UTF8.self) == "hello")
        do {
            _ = try await job.run(URL(filePath: "/usr/bin/false"), [])
            preconditionFailure("Failed commands must throw")
        } catch {}
        let pending = Task {
            try await job.run(URL(filePath: "/bin/sleep"), ["30"])
        }
        try await Task.sleep(for: .milliseconds(100))
        guard let pid = job.process?.processIdentifier else {
            preconditionFailure("The cancellation test must be running")
        }
        precondition(getpgid(pid) == pid)
        job.cancel()
        do {
            _ = try await pending.value
            preconditionFailure("Cancelled commands must throw")
        } catch is CancellationError {}
        let temporary = FileManager.default.temporaryDirectory
            .appending(path: "serials-test-\(UUID().uuidString)")
        try FileManager.default.createDirectory(
            at: temporary, withIntermediateDirectories: true
        )
        defer { try? FileManager.default.removeItem(at: temporary) }
        let seed = temporary.appending(path: "seed")
        let contents = Data("private firmware state".utf8)
        try contents.write(to: seed)
        var draft = Machine()
        draft.memoryGiB = 4
        draft.diskGiB = 64
        draft.firmware = seed.path
        draft.variables = seed.path
        draft.bootImage = seed.path
        draft.installationIso = seed.path
        let config = temporary.appending(path: "draft.json")
        try JSONEncoder().encode(draft).write(to: config)
        let host = URL(
            filePath: ProcessInfo.processInfo.environment[
                "SERIALS_TEST_HOST"
            ]!)
        // A runtime holding the VMM, whose `store` command keeps the VM's
        // files; $HOME decides where, as the sandbox container does.
        let runtime = temporary.appending(path: "runtime")
        let macos = runtime.appending(path: "Serials.app/Contents/MacOS")
        try FileManager.default.createDirectory(
            at: macos, withIntermediateDirectories: true)
        try FileManager.default.copyItem(
            at: URL(
                filePath: ProcessInfo.processInfo.environment[
                    "SERIALS_TEST_VMM"
                ]!), to: macos.appending(path: "serials"))
        let home = temporary.appending(path: "home")
        let store = home.appending(path: "Library/Application Support/Serials")
        let environment = ["HOME": home.path]
        _ = try await job.run(
            host, ["machine", "create", config.path, runtime.path],
            environment: environment)
        let provisioned = try JSONDecoder().decode(
            Machine.self, from: Data(contentsOf: config)
        )
        precondition(provisioned.id == draft.id)
        precondition(provisioned.provisioned)
        precondition(provisioned.validation == nil)
        let machines = store.appending(path: "machines/\(draft.id)")
        precondition(provisioned.disk == "store:machines/\(draft.id)/disk.img")
        precondition(
            provisioned.variables == "store:machines/\(draft.id)/vars.fd")
        let variables = machines.appending(path: "vars.fd")
        let copied = try Data(contentsOf: variables)
        precondition(copied == contents)
        try Data("updated guest variables".utf8).write(to: variables)
        let original = try Data(contentsOf: seed)
        precondition(original == contents)
        let attributes = try FileManager.default.attributesOfItem(
            atPath: machines.appending(path: "disk.img").path
        )
        precondition(attributes[.size] as? UInt64 == 64 * 1_073_741_824)
        do {
            _ = try await job.run(
                host, ["machine", "create", config.path, runtime.path],
                environment: environment)
            preconditionFailure("Existing disks must never be overwritten")
        } catch {}
        let kept = try Data(contentsOf: variables)
        precondition(kept != contents)

        // A machine from before the sandbox moves in with its identity, and
        // the originals stay where they were.
        let legacy = temporary.appending(path: "legacy")
        let tpm = legacy.appending(path: "tpm")
        try FileManager.default.createDirectory(
            at: tpm, withIntermediateDirectories: true)
        var old = Machine()
        old.disk = legacy.appending(path: "disk.img").path
        old.firmware = legacy.appending(path: "firmware.fd").path
        old.variables = legacy.appending(path: "vars.fd").path
        try Data("old disk".utf8).write(to: URL(filePath: old.disk))
        try Data("old firmware".utf8).write(to: URL(filePath: old.firmware))
        try Data("old variables".utf8).write(to: URL(filePath: old.variables))
        try Data("tpm state".utf8).write(
            to: tpm.appending(path: "tpm2-00.permall"))
        let legacyConfig = legacy.appending(path: "machine.json")
        try JSONEncoder().encode(old).write(to: legacyConfig)
        _ = try await job.run(
            host, ["machine", "import", legacyConfig.path, runtime.path],
            environment: environment)
        let moved = try JSONDecoder().decode(
            Machine.self, from: Data(contentsOf: legacyConfig))
        precondition(moved.identity == old.disk)
        precondition(moved.disk == "store:machines/\(old.id)/disk.img")
        let movedStore = store.appending(path: "machines/\(old.id)")
        let movedDisk = try Data(
            contentsOf: movedStore.appending(path: "disk.img"))
        precondition(movedDisk == Data("old disk".utf8))
        let movedTpm = try Data(
            contentsOf: movedStore.appending(path: "tpm/tpm2-00.permall"))
        precondition(movedTpm == Data("tpm state".utf8))
        precondition(FileManager.default.fileExists(atPath: old.disk))
        do {
            _ = try await job.run(
                host, ["machine", "import", legacyConfig.path, runtime.path],
                environment: environment)
            preconditionFailure("A machine moves into the store only once")
        } catch {}

        // Removing a machine empties its part of the store.
        _ = try await job.run(
            host, ["machine", "remove", legacyConfig.path, runtime.path],
            environment: environment)
        precondition(!FileManager.default.fileExists(atPath: movedStore.path))
        precondition(FileManager.default.fileExists(atPath: machines.path))
        print("Manager checks passed")
    }
}
