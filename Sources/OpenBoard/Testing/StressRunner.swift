#if TEST_TOOLS
// Included by ./build.sh --test-tools.
import AppKit
import Darwin
import OpenBoardCore

/// With `APP_STRESS=<rounds>` and a store in /tmp (`tools/stress.sh`), repeats actions on every project
/// and logs memory after each round, so a leak shows as a number that keeps climbing.
///
/// - `APP_STRESS_ONLY=pager,select` runs only the named actions; without it, the everyday ones run.
/// - `APP_STRESS_VIEWS=1` logs how many AppKit views and layers the window holds at the start.
/// - `APP_STRESS_HOLD=<seconds>` keeps the app open at the end, to look at it with `heap` or `footprint`.
enum StressRunner {
    /// What one action works with: the app, its window, the project being visited, the round.
    struct Context {
        let model: AppModel
        let window: NSWindow
        let project: Project
        let round: Int
    }

    struct Action {
        let name: String
        /// Runs in a plain stress run; the others run only when `APP_STRESS_ONLY` names them.
        let isEveryday: Bool
        let run: @MainActor (Context) async -> Void
    }

    static let actions: [Action] = [
        Action(name: "pager", isEveryday: true) { context in
            context.model.destination = .project(context.project.id)
            await pause(150)
        },
        Action(name: "tabs", isEveryday: true) { context in
            for tab in ProjectTab.allCases {
                context.model.projectTab = tab
                await pause(120)
            }
            context.model.projectTab = .workItems
        },
        Action(name: "select", isEveryday: true) { context in
            for task in context.model.tasks(forProject: context.project.id).prefix(8) {
                context.model.selectedTaskID = task.id
                await pause(120)
            }
        },
        Action(name: "type", isEveryday: true) { context in
            guard let editor = editors(in: context.window.contentView).first else { return }
            context.window.makeFirstResponder(editor)
            editor.setSelectedRange(NSRange(location: (editor.string as NSString).length, length: 0))
            for _ in 0..<5 {
                editor.insertText("\nsome **bold** and `code`", replacementRange: editor.selectedRange())
                await pause(60)
            }
            context.window.makeFirstResponder(nil)
            context.model.selectedTaskID = nil
        },
        Action(name: "search", isEveryday: true) { context in
            await openAndClose { context.model.isSearching = true } close: { context.model.isSearching = false }
        },
        Action(name: "sheet", isEveryday: true) { context in
            guard let task = context.model.tasks(forProject: context.project.id).first else { return }
            await openAndClose { context.model.openInSheet(task) } close: { context.model.taskDraft = nil }
        },
        Action(name: "theme", isEveryday: false) { context in
            await openAndClose { context.model.editTheme(of: context.project) } close: { context.model.themeEditorProjectID = nil }
        },
        Action(name: "icon", isEveryday: false) { context in
            await openAndClose { context.model.changeIcon(of: context.project) } close: { context.model.iconEditorProjectID = nil }
        },
        Action(name: "plist", isEveryday: false) { context in
            await openAndClose { context.model.isShowingProjectList = true } close: { context.model.isShowingProjectList = false }
        },
        Action(name: "sheets", isEveryday: false) { context in
            let model = context.model
            await openAndClose { model.beginNewTask() } close: { model.taskDraft = nil }
            await openAndClose { model.projectBeingEdited = context.project } close: { model.projectBeingEdited = nil }
            await openAndClose { model.isManagingProjects = true } close: { model.isManagingProjects = false }
            await openAndClose { model.archiveProjectID = context.project.id } close: { model.archiveProjectID = nil }
        },
        Action(name: "sidebar", isEveryday: false) { context in
            await openAndClose { context.model.toggleSidebar() } close: { context.model.toggleSidebar() }
        },
        Action(name: "menu", isEveryday: false) { await RightClickProbe.scan($0, after: "project switch") },
        Action(name: "overlays", isEveryday: false) { await RightClickProbe.overlays($0) },
        Action(name: "swipe", isEveryday: false) { await RightClickProbe.swipes($0) },
    ]

    static func runIfRequested(model: AppModel) async {
        let environment = ProcessInfo.processInfo.environment
        guard let rounds = environment["APP_STRESS"].flatMap(Int.init),
              let store = environment["APP_STORE"], Launch.isTemporary(store)
        else { return }
        let named = Set((environment["APP_STRESS_ONLY"] ?? "").split(separator: ",").map(String.init))
        let chosen = actions.filter { named.isEmpty ? $0.isEveryday : named.contains($0.name) }

        NSApp.activate()
        await pause(1500)
        guard let window = NSApp.windows.first(where: { $0.isVisible && $0.canBecomeMain }) else { exit(1) }
        window.makeKeyAndOrderFront(nil)
        log("STRESS start \(memory())")
        if environment["APP_STRESS_VIEWS"] != nil { logViewCensus(window) }

        for round in 1...max(rounds, 1) {
            for project in model.projects {
                let context = Context(model: model, window: window, project: project, round: round)
                for action in chosen { await action.run(context) }
            }
            log("STRESS round \(round) \(memory())")
        }
        await pause(3000)
        let popovers = NSApp.windows.filter { "\(type(of: $0))".contains("Popover") }.count
        log("STRESS settled \(memory()), popovers alive \(popovers), windows \(NSApp.windows.count)")
        if let hold = environment["APP_STRESS_HOLD"].flatMap(Double.init) {
            log("STRESS holding pid \(getpid())")
            try? await Task.sleep(for: .seconds(hold))
        }
        exit(0)
    }

    static func pause(_ milliseconds: Int) async {
        try? await Task.sleep(for: .milliseconds(milliseconds))
    }

    /// Opens something over the window, gives it time to show, closes it, and lets it go.
    static func openAndClose(_ open: () -> Void, close: () -> Void) async {
        open()
        await pause(450)
        close()
        await pause(350)
    }

    static func editors(in view: NSView?) -> [MarkdownTextView] {
        guard let view else { return [] }
        return (view as? MarkdownTextView).map { [$0] } ?? view.subviews.flatMap(editors(in:))
    }

    static func log(_ line: String) {
        FileHandle.standardError.write(Data((line + "\n").utf8))
    }

    /// How many AppKit views (by class) and layers the window holds: SwiftUI's cost shows up here.
    private static func logViewCensus(_ window: NSWindow) {
        guard let root = window.contentView?.superview else { return }
        var counts: [String: Int] = [:]
        var layers = 0
        func countViews(_ view: NSView) {
            counts[String(describing: type(of: view)).components(separatedBy: "<")[0], default: 0] += 1
            view.subviews.forEach(countViews)
        }
        func countLayers(_ layer: CALayer) {
            layers += 1
            layer.sublayers?.forEach(countLayers)
        }
        countViews(root)
        if let layer = root.layer { countLayers(layer) }
        let top = counts.sorted { $0.value > $1.value }.prefix(25).map { "\($0.value) \($0.key)" }
        log("STRESS VIEWS total \(counts.values.reduce(0, +)) views, \(layers) layers: \(top.joined(separator: ", "))")
    }

    /// Footprint is what Activity Monitor shows; malloc in use is what's alive; held is what malloc
    /// keeps from the system, freed or not.
    private static func memory() -> String {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size)
        _ = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
            }
        }
        var stats = malloc_statistics_t()
        malloc_zone_statistics(nil, &stats)
        return "footprint \(info.phys_footprint >> 20) MB, malloc in use \(stats.size_in_use >> 20) MB, held \(stats.size_allocated >> 20) MB"
    }
}
#endif
