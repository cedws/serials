import SwiftUI
import UniformTypeIdentifiers

struct WindowsMark: View {
    var size: CGFloat = 54

    var body: some View {
        Grid(horizontalSpacing: 3, verticalSpacing: 3) {
            ForEach(0..<2) { _ in
                GridRow {
                    ForEach(0..<2) { _ in
                        RoundedRectangle(cornerRadius: 2)
                            .fill(.white.opacity(0.95))
                            .frame(width: size / 2, height: size / 2)
                    }
                }
            }
        }
    }
}

struct LibraryView: View {
    @Environment(Library.self) private var library
    @State private var search = ""
    @State private var showCreation = false

    var body: some View {
        @Bindable var library = library
        NavigationSplitView {
            List(selection: $library.selected) {
                Section("Virtual machines") {
                    ForEach(
                        library.machines.filter {
                            search.isEmpty
                                || $0.name.localizedCaseInsensitiveContains(
                                    search
                                )
                        }
                    ) { machine in
                        Label {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(machine.name).fontWeight(.medium)
                                Text(
                                    library.isActive(machine)
                                        ? "Running" : "Stopped"
                                )
                                .font(.caption).foregroundStyle(.secondary)
                            }
                        } icon: {
                            Image(systemName: "desktopcomputer")
                                .foregroundStyle(
                                    library.isActive(machine)
                                        ? .green : .secondary)
                        }
                        .padding(.vertical, 5)
                        .tag(machine.id)
                    }
                }
            }
            .searchable(text: $search, prompt: "Find a virtual machine")
            .navigationSplitViewColumnWidth(min: 220, ideal: 250, max: 330)
            .safeAreaInset(edge: .bottom) {
                HStack {
                    Image(systemName: "cpu")
                    Text("Apple silicon").font(.caption)
                    Spacer()
                    Text("\(library.machines.count) VMs").font(.caption)
                }
                .foregroundStyle(.secondary).padding()
            }
        } detail: {
            if let machine = library.machines.first(where: {
                $0.id == library.selected
            }) {
                MachineView(machine: machine).id(machine.id)
            } else {
                ContentUnavailableView {
                    Label("Your Windows workspace", systemImage: "macwindow")
                } description: {
                    Text(
                        "Create a virtual machine and make room for "
                            + "everything you do on Windows.")
                } actions: {
                    Button("Create virtual machine", systemImage: "plus") {
                        showCreation = true
                    }
                    .buttonStyle(.borderedProminent).controlSize(.large)
                }
            }
        }
        .navigationTitle("Serials")
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button("New virtual machine", systemImage: "plus") {
                    showCreation = true
                }
                .keyboardShortcut("n")
            }
        }
        .sheet(isPresented: $showCreation) {
            CreationView(draft: library.runtime.draft())
        }
        .alert(
            "Serials",
            isPresented: Binding(
                get: { library.error != nil },
                set: { if !$0 { library.error = nil } }
            )
        ) {
            Button("OK", role: .cancel) { library.error = nil }
        } message: {
            Text(library.error ?? "")
        }
        .task {
            while !Task.isCancelled {
                await library.refresh()
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }
}

struct MachineView: View {
    @Environment(Library.self) private var library
    let machine: Machine
    @State private var configure = false
    @State private var confirmForce = false
    @State private var confirmRemove = false

    private var active: Bool { library.isActive(machine) }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 28) {
                HStack(alignment: .top) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(machine.name).font(.largeTitle.bold())
                        Label(
                            active ? "Running" : "Ready when you are",
                            systemImage: active ? "circle.fill" : "moon"
                        )
                        .font(.subheadline)
                        .foregroundStyle(active ? .green : .secondary)
                    }
                    Spacer()
                    Button("Configure", systemImage: "slider.horizontal.3") {
                        configure = true
                    }
                    .disabled(active)
                }
                ZStack {
                    RoundedRectangle(cornerRadius: 22)
                        .fill(
                            LinearGradient(
                                colors: [
                                    Color(red: 0.08, green: 0.2, blue: 0.48),
                                    Color(red: 0.14, green: 0.43, blue: 0.8),
                                ],
                                startPoint: .bottomLeading,
                                endPoint: .topTrailing
                            ))
                    VStack(spacing: 24) {
                        WindowsMark()
                        Text("Windows 11").font(.title2.weight(.medium))
                            .foregroundStyle(.white)
                        Button {
                            if active {
                                library.openDisplay(machine)
                            } else {
                                library.start(machine)
                            }
                        } label: {
                            Label(
                                active ? "Open display" : "Start Windows",
                                systemImage: active ? "macwindow" : "play.fill"
                            )
                            .padding(.horizontal, 12).padding(.vertical, 4)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(.white).foregroundStyle(.black)
                        .controlSize(.large)
                        .disabled(library.starting.contains(machine.id))
                    }
                    .padding(40)
                }
                .frame(height: 300)
                HStack(spacing: 12) {
                    resource("Processor", "\(machine.cpus) cores", "cpu")
                    resource("Memory", "\(machine.memoryGiB) GiB", "memorychip")
                    resource(
                        "Storage", "\(machine.diskGiB) GiB", "internaldrive")
                }
                GroupBox("Devices") {
                    VStack(spacing: 14) {
                        device("Graphics", "Virtio GPU", "display")
                        Divider()
                        device(
                            "Network",
                            machine.network
                                ? "Shared network · NAT" : "Disconnected",
                            "network")
                        Divider()
                        device(
                            "Security", "TPM 2.0 · Secure Boot firmware",
                            "lock.shield")
                        Divider()
                        device(
                            "Boot",
                            machine.bootInstaller
                                ? "Windows installer" : "Windows disk",
                            "opticaldisc")
                    }.padding(12)
                }
                if machine.bootInstaller {
                    Label(
                        "After the first setup restart, Serials switches to "
                            + "your Windows disk. Start the VM again to continue.",
                        systemImage: "info.circle"
                    )
                    .font(.callout).foregroundStyle(.secondary)
                }
                HStack {
                    Button("Show files", systemImage: "folder") {
                        NSWorkspace.shared.open(library.folder(machine))
                    }
                    Button("View log", systemImage: "doc.text") {
                        let log = library.folder(machine)
                            .appending(path: "logs/run.log")
                        if !NSWorkspace.shared.open(log) {
                            library.error = "Start the VM to create its log."
                        }
                    }
                    Spacer()
                    if active {
                        Menu {
                            Button("Shut down Windows") {
                                library.shutdown(machine)
                            }
                            Button("Force stop…", role: .destructive) {
                                confirmForce = true
                            }
                        } label: {
                            Label("Power", systemImage: "power")
                        }
                    } else {
                        Button("Delete…", role: .destructive) {
                            confirmRemove = true
                        }
                    }
                }
            }
            .padding(32).frame(maxWidth: 900)
            .frame(maxWidth: .infinity)
        }
        .sheet(isPresented: $configure) { ConfigurationView(draft: machine) }
        .confirmationDialog(
            "Force stop \(machine.name)?",
            isPresented: $confirmForce
        ) {
            Button("Force stop", role: .destructive) {
                library.forceStop(machine)
            }
        } message: {
            Text(
                "Unsaved work will be lost. Shut down Windows normally "
                    + "whenever possible.")
        }
        .confirmationDialog(
            "Delete \(machine.name)?",
            isPresented: $confirmRemove
        ) {
            Button("Delete", role: .destructive) {
                library.remove(machine)
            }
        } message: {
            Text(
                "Its disk and TPM state are deleted permanently. "
                    + "They are not moved to the Bin."
            )
        }
    }

    private func resource(
        _ title: String, _ value: String, _ icon: String
    ) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) {
                Label(title, systemImage: icon).foregroundStyle(.secondary)
                Text(value).font(.title3.weight(.semibold))
            }.frame(maxWidth: .infinity, alignment: .leading).padding(10)
        }
    }

    private func device(
        _ name: String, _ value: String, _ icon: String
    ) -> some View {
        HStack {
            Label(name, systemImage: icon)
            Spacer()
            Text(value).foregroundStyle(.secondary)
        }
    }
}

struct PathField: View {
    let title: String
    @Binding var path: String
    var iso = false

    var body: some View {
        LabeledContent(title) {
            HStack {
                Text(
                    path.isEmpty
                        ? "Not selected"
                        : URL(filePath: path)
                            .lastPathComponent
                )
                .foregroundStyle(path.isEmpty ? .secondary : .primary)
                .lineLimit(1).truncationMode(.middle).help(path)
                Button("Choose…") {
                    let panel = NSOpenPanel()
                    panel.canChooseDirectories = false
                    panel.allowsMultipleSelection = false
                    if iso {
                        panel.allowedContentTypes = [
                            UTType(filenameExtension: "iso") ?? .data
                        ]
                    }
                    if panel.runModal() == .OK, let url = panel.url {
                        path = url.path
                    }
                }
            }
        }
    }
}

struct HardwareForm: View {
    @Binding var draft: Machine
    var creating = false

    var body: some View {
        Section("General") {
            TextField("Name", text: $draft.name)
        }
        Section("CPU & memory") {
            Stepper(
                "Processors: \(draft.cpus) cores", value: $draft.cpus,
                in: 1...min(8, ProcessInfo.processInfo.processorCount))
            Stepper(
                "Memory: \(draft.memoryGiB) GiB", value: $draft.memoryGiB,
                in: 4...64, step: 2)
            Text(
                "Your Mac has \(ProcessInfo.processInfo.processorCount) cores "
                    + "and \(ProcessInfo.processInfo.physicalMemory / 1_073_741_824) "
                    + "GiB of memory. Leave resources available for macOS."
            )
            .font(.caption).foregroundStyle(.secondary)
        }
        Section("Storage") {
            if creating {
                Stepper(
                    "Capacity: \(draft.diskGiB) GiB",
                    value: $draft.diskGiB, in: 64...2048, step: 32)
                Text("The disk grows as you use it, up to this capacity.")
                    .font(.caption).foregroundStyle(.secondary)
            } else {
                LabeledContent("NVMe disk", value: "\(draft.diskGiB) GiB")
            }
        }
        Section("Graphics & input") {
            LabeledContent("Graphics adapter", value: "Virtio GPU")
            Toggle("Retina resolution", isOn: $draft.retina)
            Toggle(
                "Use Command as the Windows key",
                isOn: $draft.commandAsWindows)
            Toggle("Virtio mouse", isOn: $draft.virtioMouse)
        }
        Section("Network & security") {
            Toggle("Shared network (NAT)", isOn: $draft.network)
            LabeledContent("Security chip", value: "TPM 2.0")
            Text("Each virtual machine has its own TPM and firmware state.")
                .font(.caption).foregroundStyle(.secondary)
        }
        if !creating {
            Section("Boot") {
                Toggle("Boot Windows installer", isOn: $draft.bootInstaller)
                PathField(
                    title: "Installation ISO",
                    path: Binding(
                        get: { draft.installationIso ?? "" },
                        set: { draft.installationIso = $0.isEmpty ? nil : $0 }
                    ), iso: true)
                Text(
                    "Installer boot switches off after the first setup restart."
                )
                .font(.caption).foregroundStyle(.secondary)
                PathField(
                    title: "Guest tools ISO",
                    path: Binding(
                        get: { draft.toolsIso ?? "" },
                        set: { draft.toolsIso = $0.isEmpty ? nil : $0 }
                    ), iso: true)
                Button("Eject guest tools ISO") { draft.toolsIso = nil }
                    .disabled(draft.toolsIso == nil)
            }
        }
    }
}

struct ConfigurationView: View {
    @Environment(Library.self) private var library
    @Environment(\.dismiss) private var dismiss
    @State var draft: Machine
    @State private var error: String?

    var body: some View {
        VStack(spacing: 0) {
            Form { HardwareForm(draft: $draft) }.formStyle(.grouped)
            Divider()
            HStack {
                Text(error ?? "Changes apply the next time Windows starts.")
                    .font(.caption).foregroundStyle(
                        error == nil
                            ? Color.secondary : .red)
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save") {
                    do {
                        try library.save(draft)
                        dismiss()
                    } catch { self.error = error.localizedDescription }
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
            }.padding()
        }
        .frame(width: 640, height: 700)
    }
}

struct CreationView: View {
    @Environment(Library.self) private var library
    @Environment(\.dismiss) private var dismiss
    @State var draft: Machine
    @State private var step = 0
    @State private var source = "download"
    @State private var catalog: [MediaCatalog.Media] = []
    @State private var selection: String?
    @State private var job = CommandJob()
    @State private var working = false
    @State private var phase = ""
    @State private var error: String?
    @State private var advanced = false
    @State private var startAfterCreation = true

    var body: some View {
        VStack(spacing: 0) {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 6) {
                    Text(
                        [
                            "Make room for Windows", "Make it yours",
                            "Ready to create",
                        ][step]
                    ).font(.title.bold())
                    Text(
                        [
                            "Choose how to install Windows 11 ARM64.",
                            "Give Windows the resources it needs.",
                            "A separate workspace, built around you.",
                        ][step]
                    )
                    .foregroundStyle(.secondary)
                }
                Spacer()
                Text("\(step + 1) of 3").foregroundStyle(.secondary)
            }.padding(28)
            HStack(spacing: 6) {
                ForEach(0..<3) { index in
                    Capsule().fill(
                        index <= step
                            ? Color.accentColor
                            : Color.secondary.opacity(0.15)
                    )
                    .frame(height: 3)
                }
            }.padding(.horizontal, 28)
            Group {
                if step == 0 {
                    sourceView
                } else if step == 1 {
                    Form { HardwareForm(draft: $draft, creating: true) }
                        .formStyle(.grouped)
                } else {
                    review
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            if working {
                HStack(spacing: 12) {
                    ProgressView().controlSize(.small)
                    Text(phase).font(.callout).lineLimit(2)
                    Spacer()
                }.padding(.horizontal, 28).padding(.bottom, 16)
            }
            if let error {
                Text(error).foregroundStyle(.red).font(.callout)
                    .textSelection(.enabled).lineLimit(5)
                    .padding(.horizontal, 28).padding(.bottom, 16)
            }
            Divider()
            HStack {
                Button(working ? "Cancel operation" : "Cancel") {
                    if working { job.cancel() } else { dismiss() }
                }.keyboardShortcut(.cancelAction)
                Spacer()
                if step > 0 {
                    Button("Back") {
                        step -= 1
                        error = nil
                    }.disabled(working)
                }
                Button(step == 2 ? "Create virtual machine" : "Continue") {
                    Task { await advance() }
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
                .disabled(
                    working
                        || (step == 0 && source == "download"
                            && selection == nil)
                )
            }.padding(20)
        }
        .frame(width: 720, height: 750)
        .interactiveDismissDisabled(working)
        .onAppear { library.creating = true }
        .onDisappear { library.creating = false }
        .task { await loadCatalog() }
    }

    private var sourceView: some View {
        Form {
            Section {
                sourceCard(
                    "download", "Get Windows 11",
                    "Download directly from Microsoft", "arrow.down.circle")
                sourceCard(
                    "custom", "Use an ISO file",
                    "Install from media on your Mac", "opticaldisc")
            }
            if source == "download" {
                Section("Windows 11 · ARM64") {
                    if catalog.isEmpty {
                        Button("Load available downloads") {
                            Task { await loadCatalog() }
                        }.disabled(working)
                    } else {
                        Picker("Language & release", selection: $selection) {
                            ForEach(catalog) { media in
                                Text(
                                    "\(media.language) · \(media.languageCode) "
                                        + "· \(media.downloadSize)"
                                )
                                .tag(Optional(media.id))
                            }
                        }
                    }
                    Text(
                        "Microsoft installation media is downloaded, verified "
                            + "and converted to a bootable ISO. Allow at least "
                            + "25 GB of free space. A Windows licence is required."
                    )
                    .font(.caption).foregroundStyle(.secondary)
                }
            } else {
                Section("Installation media") {
                    PathField(
                        title: "Windows 11 ARM64 ISO",
                        path: Binding(
                            get: { draft.installationIso ?? "" },
                            set: { draft.installationIso = $0 }
                        ), iso: true)
                    Text(
                        "Choose ARM64 media. Intel x64 images cannot boot "
                            + "on this virtual machine."
                    )
                    .font(.caption).foregroundStyle(.secondary)
                }
            }
            Section {
                DisclosureGroup(
                    "Firmware & installation assets",
                    isExpanded: $advanced
                ) {
                    PathField(title: "Secure Boot UEFI", path: $draft.firmware)
                    PathField(
                        title: "Variables template", path: $draft.variables)
                    PathField(
                        title: "Guest tools ISO",
                        path: Binding(
                            get: { draft.toolsIso ?? "" },
                            set: { draft.toolsIso = $0 }
                        ), iso: true)
                    Text(
                        "Firmware state is copied for each VM. Installation "
                            + "boot media is prepared from your selected ISO."
                    )
                    .font(.caption).foregroundStyle(.secondary)
                }
            }
        }
        .formStyle(.grouped).disabled(working)
    }

    private func sourceCard(
        _ value: String, _ title: String, _ subtitle: String, _ icon: String
    ) -> some View {
        Button {
            if source != value { draft.installationIso = nil }
            source = value
            error = nil
        } label: {
            HStack(spacing: 16) {
                Image(systemName: icon).font(.title).frame(width: 36)
                    .foregroundStyle(.tint)
                VStack(alignment: .leading, spacing: 5) {
                    Text(title).font(.headline)
                    Text(subtitle).font(.callout).foregroundStyle(.secondary)
                }
                Spacer()
                Image(
                    systemName: source == value
                        ? "checkmark.circle.fill" : "circle"
                )
                .foregroundStyle(
                    source == value
                        ? Color.accentColor : .secondary)
            }.padding(.vertical, 10).contentShape(Rectangle())
        }.buttonStyle(.plain)
    }

    private var review: some View {
        Form {
            Section("\(draft.name) · Windows 11 ARM64") {
                LabeledContent("Processor", value: "\(draft.cpus) cores")
                LabeledContent("Memory", value: "\(draft.memoryGiB) GiB")
                LabeledContent("Disk capacity", value: "\(draft.diskGiB) GiB")
                LabeledContent("Graphics", value: "Virtio GPU")
                LabeledContent(
                    "Network",
                    value: draft.network
                        ? "Shared network" : "Disconnected")
                LabeledContent("Security", value: "Private TPM 2.0")
            }
            Section("Installation") {
                LabeledContent(
                    "Source",
                    value: source == "download"
                        ? "Microsoft download" : "Local ISO")
                Text(
                    "Windows Setup will open in a separate display window. "
                        + "After its first restart, start the VM again to "
                        + "continue setup from your Windows disk."
                )
                .foregroundStyle(.secondary)
                Toggle(
                    "Start installation after creating",
                    isOn: $startAfterCreation)
            }
            Section("Location") {
                Text(library.directory.path).font(.caption)
                    .foregroundStyle(.secondary).textSelection(.enabled)
            }
        }.formStyle(.grouped)
    }

    private func loadCatalog() async {
        guard !working else { return }
        working = true
        phase = "Getting available Windows downloads…"
        error = nil
        defer { working = false }
        do {
            let data = try await job.run(
                library.media,
                [
                    "catalog", "--windows", "11", "--arch", "arm64",
                    "--media", "consumer", "--json", "--cache-dir",
                    URL(filePath: library.runtime.assets)
                        .appending(path: "media-cache").path,
                ])
            catalog = try JSONDecoder().decode(MediaCatalog.self, from: data)
                .media
            selection =
                catalog.first(where: {
                    $0.languageCode.lowercased() == "en-us"
                })?.id ?? catalog.first?.id
            if catalog.isEmpty {
                error =
                    "Microsoft’s catalogue has no matching ARM64 media. "
                    + "You can choose a local ISO instead."
            }
        } catch is CancellationError {
            self.error = "Download cancelled. You can try again."
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func advance() async {
        error = nil
        if step == 0 {
            var validationDraft = draft
            if source == "download" {
                validationDraft.bootInstaller = false
                validationDraft.installationIso = nil
            }
            if let message = validationDraft.validation {
                error = message
                advanced = true
                return
            }
            step = 1
        } else if step == 1 {
            step = 2
        } else {
            await create()
        }
    }

    private func create() async {
        working = true
        defer { working = false }
        do {
            if source == "download", draft.installationIso == nil,
                let media = catalog.first(where: {
                    $0.id == selection
                })
            {
                phase =
                    "Downloading and preparing Windows. This may take "
                    + "several minutes…"
                let root = URL(filePath: library.runtime.assets)
                let destination = root.appending(
                    path: "media/windows-\(draft.id).iso"
                )
                try FileManager.default.createDirectory(
                    at: destination.deletingLastPathComponent(),
                    withIntermediateDirectories: true
                )
                let partial = destination.appendingPathExtension("partial")
                let poll = Task {
                    while !Task.isCancelled {
                        if let log = job.output,
                            let text = try? String(
                                contentsOf: log, encoding: .utf8),
                            let line = text.components(separatedBy: .newlines)
                                .last(where: { $0.contains("==>") })
                        {
                            phase = line.replacingOccurrences(
                                of: "\u{1B}\\[[0-9;]*m", with: "",
                                options: .regularExpression
                            ).replacingOccurrences(of: "==> ", with: "")
                        }
                        try? await Task.sleep(for: .seconds(1))
                    }
                }
                defer { poll.cancel() }
                _ = try await job.run(
                    library.media,
                    [
                        "build", "--windows", "11", "--arch", "arm64",
                        "--lang", media.languageCode, "--media", media.fileName,
                        "--out", partial.path, "--cache-dir",
                        root.appending(path: "media-cache").path,
                    ], environment: ["SERIALS_WIMLIB": library.runtime.wimlib])
                try FileManager.default.moveItem(at: partial, to: destination)
                draft.installationIso = destination.path
            }
            phase = "Creating your virtual machine…"
            try await library.create(draft, job: job)
            if startAfterCreation,
                let machine = library.machines.first(where: {
                    $0.id == draft.id
                })
            {
                library.start(machine)
            }
            dismiss()
        } catch is CancellationError {
            error = "Download cancelled. Downloaded data is kept for retry."
        } catch {
            self.error = error.localizedDescription
        }
    }
}
