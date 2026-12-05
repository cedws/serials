import SwiftUI

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    var library: Library?

    func applicationShouldTerminate(
        _ sender: NSApplication
    ) -> NSApplication.TerminateReply {
        guard library?.busy == true else { return .terminateNow }
        let alert = NSAlert()
        alert.messageText = "Serials is still in use"
        alert.informativeText =
            "Shut down running virtual machines and "
            + "finish or cancel VM creation before quitting."
        alert.addButton(withTitle: "Keep Serials open")
        alert.runModal()
        return .terminateCancel
    }

    func applicationShouldTerminateAfterLastWindowClosed(
        _ sender: NSApplication
    ) -> Bool { false }
}

#if !MANAGER_TESTS
    @main
    struct SerialsApp: App {
        @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
        @State private var library: Library?
        @State private var startupError: String?

        var body: some Scene {
            Window("Serials", id: "library") {
                Group {
                    if let library {
                        LibraryView().environment(library)
                    } else {
                        ContentUnavailableView {
                            Label(
                                "Serials could not start",
                                systemImage: "exclamationmark.triangle")
                        } description: {
                            Text(
                                startupError ?? "Loading your virtual machines…"
                            )
                        }
                    }
                }
                .frame(minWidth: 940, minHeight: 700)
                .task {
                    guard library == nil else { return }
                    do {
                        guard let resources = Bundle.main.resourceURL else {
                            throw ManagerError(
                                message: "Missing app resources.")
                        }
                        let runtime = try Runtime.load(resources: resources)
                        let model = Library(
                            resources: resources, runtime: runtime)
                        delegate.library = model
                        library = model
                    } catch {
                        startupError = error.localizedDescription
                    }
                }
            }
            .defaultSize(width: 1100, height: 800)
            .commands {
                CommandGroup(replacing: .newItem) {
                    Button("Show virtual machines") {
                        NSApp.windows.first?.makeKeyAndOrderFront(nil)
                    }.keyboardShortcut("0")
                }
            }
        }
    }
#endif
