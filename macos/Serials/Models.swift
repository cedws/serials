import Foundation

struct Machine: Codable, Identifiable, Equatable, Sendable {
    var id = UUID().uuidString
    var name = "Windows 11"
    var cpus = min(4, ProcessInfo.processInfo.processorCount)
    var memoryGiB = 8
    var diskGiB = 128
    var network = true
    var retina = true
    var commandAsWindows = true
    var virtioMouse = false
    var firmware = ""
    var variables = ""
    var disk = ""
    var bootImage = ""
    var toolsIso: String?
    var installationIso: String?
    var bootInstaller = true
    /// Seeds the guest's SMBIOS UUID; set when a machine moves into the
    /// sandbox's VM store so its identity does not change with its path.
    var identity: String?

    /// Once provisioned, the machine's files are in the VM store, which only
    /// the sandboxed VMM can see.
    var provisioned: Bool { !disk.isEmpty }

    var validation: String? {
        if name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return "Give your virtual machine a name."
        }
        if name.utf8.count > 160 {
            return "Use a shorter virtual machine name."
        }
        if !(1...8).contains(cpus) || !(4...64).contains(memoryGiB) {
            return "Choose 1–8 processors and 4–64 GiB of memory."
        }
        if !(64...2048).contains(diskGiB) {
            return "Windows needs a disk of at least 64 GiB."
        }
        for (label, path) in [
            ("UEFI firmware", firmware),
            ("firmware variables template", variables),
        ] where !provisioned {
            if !FileManager.default.fileExists(atPath: path) {
                return "Choose an existing \(label)."
            }
        }
        if bootInstaller && installationIso == nil {
            return "Choose an installation ISO."
        }
        for path in [toolsIso, installationIso].compactMap({ $0 }) {
            if !FileManager.default.fileExists(atPath: path) {
                return
                    "Media is missing: \(URL(filePath: path).lastPathComponent)"
            }
        }
        return nil
    }
}

struct Runtime: Decodable {
    let wimlib: String
    let assets: String

    static func load(resources: URL) throws -> Runtime {
        try JSONDecoder().decode(
            Runtime.self,
            from: Data(contentsOf: resources.appending(path: "Runtime.json"))
        )
    }

    func draft() -> Machine {
        let root = URL(filePath: assets)
        var machine = Machine()
        machine.firmware =
            root.appending(
                path: "firmware/AAVMF_CODE.secboot.fd"
            ).path
        machine.variables =
            root.appending(
                path: "firmware/AAVMF_VARS.ms.fd"
            ).path
        let tools = root.appending(path: "media/tools.iso").path
        if FileManager.default.fileExists(atPath: tools) {
            machine.toolsIso = tools
        }
        return machine
    }
}

struct MediaCatalog: Decodable {
    let media: [Media]

    struct Media: Decodable, Identifiable, Hashable {
        let fileName: String
        let languageCode: String
        let language: String
        let architecture: String
        let size: UInt64
        var id: String { fileName }
        var downloadSize: String {
            ByteCountFormatter.string(
                fromByteCount: Int64(size), countStyle: .file
            )
        }

        enum CodingKeys: String, CodingKey {
            case fileName = "file_name"
            case languageCode = "language_code"
            case language, architecture, size
        }
    }
}

struct RunningState: Decodable, Sendable {
    let pid: Int32
}

struct ManagerError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}
