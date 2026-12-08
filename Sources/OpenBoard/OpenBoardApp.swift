import AppKit
import OpenBoardCore
import SwiftUI

struct OpenBoardApp: App {
    @NSApplicationDelegateAdaptor private var appDelegate: AppDelegate
    @ViewState private var launch = Launch.start()

    var body: some Scene {
        Window("OpenBoard", id: "main") {
            Group {
                switch launch {
                case .ready(let model):
                    ContentView(model: model)
                        .task { await model.watchGitHub() }
                        .modifier(PeerLifecycle(model: model))
                        .runsTestTools(model)
                case .failed(let message):
                    ContentUnavailableView(
                        "Can’t Open Your Data",
                        systemImage: "exclamationmark.triangle",
                        description: Text(message)
                    )
                    .frame(minWidth: 480, minHeight: 320)
                }
            }
            .modifier(Themed())
            .defaultAppStorage(Launch.defaults)
        }
        .defaultSize(width: 1280, height: 800)
        .windowStyle(.hiddenTitleBar)
        .restorationBehavior(.disabled)
        .commands {
            AppCommands(model: launch.model)
        }

        Settings {
            SettingsView(model: launch.model)
                .modifier(Themed())
                .defaultAppStorage(Launch.defaults)
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        DockIcon.follow(Launch.defaults)
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }
}

enum Launch {
    case ready(AppModel)
    case failed(String)

    var model: AppModel? {
        guard case .ready(let model) = self else { return nil }
        return model
    }

    private static let testStore: String? = ProcessInfo.processInfo.environment["APP_STORE"]

    /// Test runs (a store in /tmp) get their own, freshly cleared settings, so they never touch the user's.
    static let defaults: UserDefaults = {
        let defaults: UserDefaults
        if let testStore, isTemporary(testStore) {
            let suite = "com.igorsyrbu.openboard.test"
            defaults = UserDefaults(suiteName: suite) ?? .standard
            defaults.removePersistentDomain(forName: suite)
            // `APP_SET=cardStyle=solid,workLayout=list` starts a test run with other settings.
            for pair in (ProcessInfo.processInfo.environment["APP_SET"] ?? "").split(separator: ",") {
                let parts = pair.split(separator: "=", maxSplits: 1).map(String.init)
                if parts.count == 2 { defaults.set(parts[1], forKey: parts[0]) }
            }
        } else {
            defaults = .standard
            adoptPreviousSettings(into: defaults)
        }
        SettingKey.registerDefaults(in: defaults)
        return defaults
    }()

    static func start() -> Launch {
        let environment = ProcessInfo.processInfo.environment
        let path = testStore ?? defaultStorePath()
        // Data kept under the app's previous name (OpenAgile) comes along the first time.
        if testStore == nil { _ = adoptPreviousData(storePath: path) }
        do {
            let store = try ProjectStore.open(path: path)
            if environment["APP_SEED"] == "1" {
                guard let testStore, isTemporary(testStore) else {
                    return .failed("Sample data is only written to a store in /tmp (set APP_STORE).")
                }
                try TestTools.seed(store)
            }
            let model = AppModel(store: store, storePath: path, defaults: defaults)
            if testStore == nil {
                Backups.runIfDue(model: model)
            }
            return .ready(model)
        } catch {
            return .failed(error.userMessage)
        }
    }

    /// Started on a store in /tmp: tests, seed data, and snapshots.
    static var isTest: Bool { testStore.map(isTemporary) ?? false }

    static func isTemporary(_ path: String) -> Bool {
        path.hasPrefix("/tmp/") || path.hasPrefix("/private/tmp/")
    }

    /// Settings kept under the app's previous name (OpenAgile) come along once; ones already set stay.
    private static func adoptPreviousSettings(into defaults: UserDefaults) {
        let adopted = "adoptedPreviousSettings"
        guard !defaults.bool(forKey: adopted),
              let previous = defaults.persistentDomain(forName: "com.igorsyrbu.openagile") else { return }
        for (key, value) in previous where defaults.object(forKey: key) == nil {
            defaults.set(value, forKey: key)
        }
        defaults.set(true, forKey: adopted)
    }

    private static func defaultStorePath() -> String {
        URL.applicationSupportDirectory
            .appending(path: "OpenBoard", directoryHint: .isDirectory)
            .appending(path: "OpenBoard.sqlite")
            .path(percentEncoded: false)
    }
}
