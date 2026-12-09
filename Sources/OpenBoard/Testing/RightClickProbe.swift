#if TEST_TOOLS
// Included by ./build.sh --test-tools.
import AppKit

/// Checks that a right-click anywhere in the sidebar opens a menu, after project switches, trackpad
/// swipes, and everything that opens over the window. Used by the stress runner's `menu`, `swipe`,
/// and `overlays` actions; logs `RIGHTCLICK` lines.
enum RightClickProbe {
    typealias Context = StressRunner.Context

    /// Right-clicks down the sidebar every 14 points, and the current project's icon.
    static func scan(_ context: Context, after step: String) async {
        let window = context.window
        let height = window.contentView?.bounds.height ?? window.frame.height
        var missed: [String] = []
        let points = stride(from: 70.0, through: height - 50, by: 14).map { ("y\(Int($0))", NSPoint(x: 90, y: height - $0)) }
            + [("icon", NSPoint(x: 97, y: 18))]
        for (name, point) in points {
            if await rightClick(window, at: point) == nil { missed.append(name) }
            await StressRunner.pause(40)
        }
        let page = context.model.spaceProject?.name ?? "-"
        StressRunner.log("STRESS RIGHTCLICK round \(context.round) after \(step), on \(page): \(points.count) clicks, no menu at \(missed.isEmpty ? "none" : missed.joined(separator: " "))")
    }

    /// Opens and closes what the project menu and shortcuts open, scanning after each.
    static func overlays(_ context: Context) async {
        let model = context.model
        let project = context.project
        let window = context.window
        let cases: [(String, () -> Void, () -> Void)] = [
            ("rename", { model.beginRename(project) }, { model.renamingProjectID = nil }),
            ("icon editor", { model.changeIcon(of: project) }, { model.iconEditorProjectID = nil }),
            ("theme editor", { model.editTheme(of: project) }, { model.themeEditorProjectID = nil }),
            ("project settings", { model.projectBeingEdited = project }, { model.projectBeingEdited = nil }),
            ("manage projects", { model.isManagingProjects = true }, { model.isManagingProjects = false }),
            ("archive", { model.archiveProjectID = project.id }, { model.archiveProjectID = nil }),
            ("search", { model.isSearching = true }, { model.isSearching = false }),
            ("new work item", { model.beginNewTask() }, { model.taskDraft = nil }),
            ("new project", { model.beginNewProject() }, { model.cancelNewProject() }),
            ("notes focused", {
                model.selectedTaskID = model.tasks(forProject: project.id).first?.id
                if let editor = StressRunner.editors(in: window.contentView).first { window.makeFirstResponder(editor) }
            }, {
                window.makeFirstResponder(nil)
                model.selectedTaskID = nil
            }),
        ]
        for (name, open, close) in cases {
            await StressRunner.openAndClose(open, close: close)
            await scan(context, after: name)
        }
    }

    /// Two-finger swipes as the trackpad sends them: full ones, one let go early, two in quick
    /// succession, and past either end.
    static func swipes(_ context: Context) async {
        let model = context.model
        let swipe = { (steps: Int, dx: Double) in await Swipe.run(steps: steps, dx: dx, model: model) }
        let cases: [(String, () async -> Void)] = [
            ("full next", { await swipe(14, -25) }),
            ("full back", { await swipe(14, 25) }),
            ("let go early", { await swipe(3, -10) }),
            ("quick pair", { await swipe(6, -40); await swipe(6, -40) }),
            ("past the end", { for _ in 0...model.projects.count { await swipe(8, -40) } }),
            ("past the start", { for _ in 0...model.projects.count { await swipe(8, 40) } }),
        ]
        for (name, run) in cases {
            await run()
            await StressRunner.pause(800)
            await scan(context, after: name)
        }
    }

    /// Sends a right click through the event queue, like a real one, so event monitors see it too.
    /// Returns the first item of the menu that opened, and closes it.
    static func rightClick(_ window: NSWindow, at point: NSPoint) async -> String? {
        let opened = OpenedMenu()
        let observer = NotificationCenter.default.addObserver(
            forName: NSMenu.didBeginTrackingNotification, object: nil, queue: nil
        ) { note in
            guard let menu = note.object as? NSMenu else { return }
            opened.first = menu.items.first(where: { !$0.isSeparatorItem })?.title ?? "(empty)"
            // The menu runs its own event loop; a timer in its run loop mode closes it.
            nonisolated(unsafe) let tracking = menu
            let timer = Timer(timeInterval: 0.05, repeats: false) { _ in tracking.cancelTrackingWithoutAnimation() }
            RunLoop.current.add(timer, forMode: .common)
            RunLoop.current.add(timer, forMode: .eventTracking)
        }
        defer { NotificationCenter.default.removeObserver(observer) }
        for type in [NSEvent.EventType.rightMouseDown, .rightMouseUp] {
            guard let event = NSEvent.mouseEvent(
                with: type, location: point, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1
            ) else { continue }
            NSApp.postEvent(event, atStart: false)
        }
        // Menus come up as the queue reaches the click, or a moment later (`SidebarMenuFallback`).
        for _ in 0..<8 where opened.first == nil { await StressRunner.pause(50) }
        return opened.first
    }
}

/// A two-finger swipe, as scroll events with the trackpad's phases, handed to the sidebar's pager.
private enum Swipe {
    static func run(steps: Int, dx: Double, model: AppModel) async {
        send(0, phase: .began, model: model)
        for _ in 0..<steps {
            send(dx, phase: .changed, model: model)
            await StressRunner.pause(12)
        }
        send(0, phase: .ended, model: model)
        for step in 0..<6 {
            send(dx / 2, momentum: step == 0 ? .began : step == 5 ? .ended : .changed, model: model)
        }
    }

    private static func send(_ dx: Double, phase: NSEvent.Phase = [], momentum: NSEvent.Phase = [], model: AppModel) {
        guard let event = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2, wheel1: 0, wheel2: Int32(dx), wheel3: 0)
        else { return }
        event.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
        event.setDoubleValueField(.scrollWheelEventPointDeltaAxis2, value: dx)
        // CGEvent's codes differ from NSEvent's: began 1, changed 2, ended 4; momentum begin 1, continue 2, end 3.
        let scrollPhase: Int64 = phase.contains(.began) ? 1 : phase.contains(.changed) ? 2 : phase.contains(.ended) ? 4 : 0
        let momentumPhase: Int64 = momentum.contains(.began) ? 1 : momentum.contains(.changed) ? 2 : momentum.contains(.ended) ? 3 : 0
        event.setIntegerValueField(.scrollWheelEventScrollPhase, value: scrollPhase)
        event.setIntegerValueField(.scrollWheelEventMomentumPhase, value: momentumPhase)
        if let scroll = NSEvent(cgEvent: event) { _ = model.pager.handle(scroll, inside: true, model: model) }
    }
}

/// The first item of a context menu that opened, written from the menu's notification.
private nonisolated final class OpenedMenu: @unchecked Sendable {
    var first: String?
}
#endif
