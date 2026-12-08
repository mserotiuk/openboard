import Foundation
import OpenBoardCore

/// Where the process starts. The agent command (`openboard`) is a link to this same executable,
/// which saves shipping a second copy of the core: started under that name, it runs the command
/// line and exits before any window or Dock icon exists.
@main
enum Entry {
    static func main() {
        #if TEST_TOOLS
        if let role = ProcessInfo.processInfo.environment["APP_PEER_PROBE"] {
            Task {
                do { try await PeerProbe.run(role); exit(0) }
                catch { FileHandle.standardError.write(Data((error.localizedDescription + "\n").utf8)); exit(1) }
            }
            RunLoop.main.run()
            return
        }
        #endif
        let name = CommandLine.arguments.first.map { URL(fileURLWithPath: $0).lastPathComponent }
        if name == "openboard" {
            exit(runCommandLine(arguments: Array(CommandLine.arguments.dropFirst())))
        }
        // No Resume: macOS would restore the window from saved state (and photograph it after every
        // change to save that state). Saved state from a run without a restorable window reopens
        // nothing, so the app would start with no window. `MainWindowSetup` saves the frame instead.
        UserDefaults.standard.register(defaults: ["ApplePersistenceIgnoreState": true])
        OpenBoardApp.main()
    }
}
