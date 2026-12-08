#if TEST_TOOLS
// Only in builds with test tools (./build.sh); shipped builds (--dmg) leave it out.
import AppKit
import OpenBoardCore

/// With `APP_SNAPSHOT=<folder>`, photographs every page in light and dark mode, then quits.
enum SnapshotRunner {
    static func runIfRequested(model: AppModel) async {
        guard let folder = ProcessInfo.processInfo.environment["APP_SNAPSHOT"] else { return }
        guard let store = ProcessInfo.processInfo.environment["APP_STORE"], Launch.isTemporary(store) else {
            log("SNAPSHOT refused: set APP_STORE to a path in /tmp")
            exit(1)
        }
        let output = URL(fileURLWithPath: folder, isDirectory: true)
        try? FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)

        NSApp.activate()
        try? await Task.sleep(for: .milliseconds(800))
        guard let window = NSApp.windows.first(where: { $0.isVisible && $0.canBecomeMain }) else {
            log("SNAPSHOT no window")
            exit(1)
        }
        window.setContentSize(NSSize(width: 1500, height: 900))
        // Liquid Glass doesn't show in a cached window image, so the shots use solid cards.
        model.defaults.set(CardStyle.solid.rawValue, forKey: SettingKey.cardStyle)
        window.makeKeyAndOrderFront(nil)

        try? await Task.sleep(for: .milliseconds(300))
        logLights(window, "at launch")
        var pages = [SnapshotPage(name: "home", destination: .home)]
        if let project = model.projects.first {
            seedGitHubSnapshot(model: model, project: project)
            let destination = Destination.project(project.id)
            pages += [
                SnapshotPage(name: "overview", destination: destination, tab: .overview),
                SnapshotPage(name: "kanban", destination: destination),
                SnapshotPage(name: "kanban-inspector", destination: destination, selectsTask: true),
                SnapshotPage(name: "kanban-dragging", destination: destination, dragsTask: true),
                SnapshotPage(name: "kanban-filtered", destination: destination, priorities: [.urgent, .high]),
                SnapshotPage(name: "list", destination: destination, layout: .list),
                SnapshotPage(name: "labels", destination: destination, tab: .labels),
                SnapshotPage(name: "modules", destination: destination, tab: .modules),
                SnapshotPage(name: "search", destination: destination, searches: true),
            ]
        }

        for page in pages {
            for (mode, appearance) in modes {
                NSApp.appearance = NSAppearance(named: appearance)
                model.defaults.set(page.layout.rawValue, forKey: SettingKey.workLayout)
                model.destination = page.destination
                model.projectTab = page.tab
                model.priorityFilter = page.priorities
                model.isSearching = page.searches
                model.selectedTaskID = page.selectsTask ? firstInProgressTask(in: model)?.id : nil
                model.dragging = page.dragsTask ? sampleDrag(in: model) : nil
                try? await Task.sleep(for: .milliseconds(800))
                capture(window, to: output.appending(path: "\(page.name)-\(mode).png"))
            }
        }
        // Switching light and dark makes AppKit lay out the title bar again; the lights must stay put.
        logLights(window, "after light and dark")
        model.clearFilters()
        model.isSearching = false
        model.dragging = nil
        await captureSwipe(model: model, window: window, output: output)
        await checkNewProject(model: model, window: window, output: output)
        await checkSearch(model: model, window: window, output: output)
        model.defaults.set(WorkLayout.kanban.rawValue, forKey: SettingKey.workLayout)
        await checkDrops(model: model, window: window, output: output)
        await checkShortcuts(model: model, window: window)
        await checkProjectMenu(model: model, window: window, output: output)
        await checkOneAtATime(model: model, window: window)
        await checkProjectList(model: model, window: window, output: output)
        await checkReturnCreates(model: model, window: window)
        await captureLivePreview(model: model, window: window, output: output)
        await checkOpenInSheet(model: model, window: window, output: output)

        if let project = model.projects.first {
            model.destination = .project(project.id)
            model.projectTab = .workItems
            await captureSheets(window: window, output: output) {
                model.beginNewTask()
            } dismiss: {
                model.taskDraft = nil
            } name: { "new-work-item-\($0)" }
            await captureSheets(window: window, output: output) {
                model.projectBeingEdited = project
            } dismiss: {
                model.projectBeingEdited = nil
            } name: { "project-settings-\($0)" }
        }

        await seedPeerSettings(model)
        let settingsItem = NSApp.mainMenu?.items.first?.submenu?.items.first { $0.keyEquivalent == "," }
        if let settingsItem, let action = settingsItem.action {
            NSApp.sendAction(action, to: settingsItem.target, from: settingsItem)
        }
        try? await Task.sleep(for: .milliseconds(900))
        if let settings = NSApp.windows.first(where: { $0 !== window && $0.isVisible && $0.canBecomeKey }) {
            for (mode, appearance) in modes {
                NSApp.appearance = NSAppearance(named: appearance)
                for tab in SettingsTab.allCases {
                    model.defaults.set(tab.rawValue, forKey: SettingKey.settingsTab)
                    try? await Task.sleep(for: .milliseconds(600))
                    capture(settings, to: output.appending(path: "settings-\(tab.rawValue)-\(mode).png"))
                }
            }
        } else {
            log("SNAPSHOT no settings window")
        }
        log("SNAPSHOT done \(output.path)")
        exit(0)
    }

    /// Pair two temporary stores through the test loopback listener. The screenshot
    /// shows a real successful exchange without publishing a tailnet address or code.
    private static func seedPeerSettings(_ model: AppModel) async {
        do {
            let server = try PeerService(path: model.storePath, test: true, loopback: true)
            model.peerService = server
            model.defaults.set("Example Mac", forKey: SettingKey.peerName)
            model.defaults.set(true, forKey: SettingKey.peerEnabled)
            await model.configurePeers()
            for _ in 0..<100 {
                if await server.status().address != nil { break }
                try await Task.sleep(for: .milliseconds(50))
            }
            let code = try await server.pairingCode()
            let path = URL(filePath: model.storePath).deletingLastPathComponent().appending(path: "peer.sqlite").path
            let client = try PeerService(path: path, test: true, loopback: true)
            await client.configure(enabled: true, name: "Example iPhone", listen: false)
            try await client.connect(host: "127.0.0.1", peer: nil, code: code)
            await client.configure(enabled: false, name: "Example iPhone", listen: false)
            model.peerStatus = await server.status()
        } catch { log("PEER snapshot pairing failed: \(error.localizedDescription)") }
    }

    /// Add read-only fixture data without calling GitHub or using a real account.
    private static func seedGitHubSnapshot(model: AppModel, project: Project) {
        do {
            let tasks = try model.store.tasks(projectId: project.id)
            guard let task = tasks.first(where: { $0.status == .doing }) else { return }
            let source = try model.store.exportJson()
            guard var file = try JSONSerialization.jsonObject(with: Data(source.utf8)) as? [String: Any] else { return }
            let repo = "example/website"
            file["github"] = [
                "repos": [
                    ["project_id": project.id, "repo": repo, "is_default": true, "last_sync_at": Int64(Date().addingTimeInterval(-3600).timeIntervalSince1970 * 1000)],
                    ["project_id": project.id, "repo": "example/design-system", "is_default": false],
                ],
                "bindings": [[
                    "task_id": task.id, "project_id": project.id, "repo": repo, "number": 42,
                    "attempted": false, "missing": false,
                    "snapshot": ["title": task.title, "notes": task.notes, "closed": false, "labels": [], "milestone": NSNull()],
                    "comments": [["id": 1, "author": "example-reviewer", "body": "The copy is ready for review.",
                                  "created_at": "2026-12-01T10:00:00Z", "url": "https://github.com/example/website/issues/42#issuecomment-1"]],
                    "times": ["title": 0, "notes": 0, "closed": 0, "labels": 0, "milestone": 0],
                ]],
            ]
            let data = try JSONSerialization.data(withJSONObject: file)
            _ = try model.store.importJson(json: String(decoding: data, as: UTF8.self), mode: .merge)
            model.reload()
        } catch {
            log("GITHUB fixture failed: \(error)")
        }
    }

    /// ⌘P opens the list of all projects; typing filters it and Return slides to the match. Logs
    /// `PROJECTLIST` lines and saves `project-list-light/dark.png`.
    private static func checkProjectList(model: AppModel, window: NSWindow, output: URL) async {
        guard let last = model.projects.last else { return }
        press("p", [.command])
        try? await Task.sleep(for: .milliseconds(900))
        let popover = NSApp.windows.first { "\(type(of: $0))".contains("Popover") && $0.isVisible }
        log("PROJECTLIST ⌘P -> open \(model.isShowingProjectList), popover on screen \(popover != nil)")
        if let popover {
            for (mode, appearance) in modes {
                NSApp.appearance = NSAppearance(named: appearance)
                try? await Task.sleep(for: .milliseconds(400))
                capture(popover, to: output.appending(path: "project-list-\(mode).png"))
            }
            NSApp.appearance = NSAppearance(named: .aqua)
            if let editor = popover.firstResponder as? NSTextView {
                editor.insertText(last.name, replacementRange: editor.selectedRange())
                try? await Task.sleep(for: .milliseconds(300))
                editor.doCommand(by: #selector(NSResponder.insertNewline(_:)))
            }
        }
        try? await Task.sleep(for: .milliseconds(1000))
        log("PROJECTLIST typed '\(last.name)', Return -> list open \(model.isShowingProjectList), sidebar on \(model.spaceProject?.name ?? "-")")
        model.isShowingProjectList = false
        if let first = model.projects.first { model.pager.show(first.id, model: model) }
        try? await Task.sleep(for: .milliseconds(800))
    }

    /// Opening one thing over the window closes the other: ⌘K and ⌘N swap, and a sheet gives way to
    /// another sheet. Logs `MODAL` lines with what's open, in the model and on screen.
    private static func checkOneAtATime(model: AppModel, window: NSWindow) async {
        if let project = model.projects.first {
            model.destination = .project(project.id)
            model.projectTab = .workItems
        }
        func state(_ step: String) {
            let open = [
                model.isSearching ? "search" : nil,
                model.taskDraft != nil ? "new work item" : nil,
                model.isManagingProjects ? "manage projects" : nil,
            ].compactMap(\.self)
            // The sheets differ in width (New work item is 640 points), which tells which one is up.
            let sheet = window.attachedSheet.map { "\(Int($0.frame.width)) wide" } ?? "none"
            log("MODAL \(step) -> open \(open), sheet on screen: \(sheet)")
        }
        let steps: [(String, String, NSEvent.ModifierFlags)] = [
            ("⌘K", "k", [.command]),
            ("then ⌘N", "n", [.command]),
            ("then ⌘K", "k", [.command]),
            ("then ⌥⌘P", "p", [.command, .option]),
            ("then ⌘N", "n", [.command]),
            ("then ⌥⌘P", "p", [.command, .option]),
        ]
        for (step, key, modifiers) in steps {
            press(key, modifiers)
            try? await Task.sleep(for: .milliseconds(900))
            state(step)
        }
        model.isManagingProjects = false
        model.taskDraft = nil
        model.isSearching = false
        try? await Task.sleep(for: .milliseconds(600))
    }

    /// The task panel's notes with the caret on one line: that line shows its Markdown, the others
    /// show formatted. Logs a `MARKDOWN` line and saves `notes-editing-light/dark.png`.
    private static func captureLivePreview(model: AppModel, window: NSWindow, output: URL) async {
        guard let project = model.projects.first,
              let task = model.tasks(forProject: project.id).first(where: { $0.notes.contains("Pick a photo") })
        else { return }
        model.destination = .project(project.id)
        model.projectTab = .workItems
        model.selectedTaskID = task.id
        try? await Task.sleep(for: .milliseconds(900))
        func editors(in view: NSView) -> [MarkdownTextView] {
            (view as? MarkdownTextView).map { [$0] } ?? view.subviews.flatMap(editors(in:))
        }
        // The panel's notes: the editor holding the task's notes.
        guard let content = window.contentView,
              let notes = editors(in: content).first(where: { $0.string == task.notes }) ?? editors(in: content).first
        else {
            log("MARKDOWN no notes editor")
            return
        }
        window.makeFirstResponder(notes)
        let line = (notes.string as NSString).range(of: "Pick a photo")
        notes.setSelectedRange(NSRange(location: NSMaxRange(line), length: 0))
        try? await Task.sleep(for: .milliseconds(400))
        let hidden = notes.textStorage.map { storage in
            (0..<storage.length).filter { storage.attribute(.markdownHidden, at: $0, effectiveRange: nil) != nil }.count
        } ?? 0
        log("MARKDOWN caret on 'Pick a photo' -> focused \(notes.isFocused), \((notes.string as NSString).length) characters, hidden elsewhere \(hidden), editors \(editors(in: content).count)")
        // ```java``` on one line reads as inline code: backticks hidden, the word in code type.
        let sample = NSTextStorage(string: "```java```")
        MarkdownStyler.style(sample, active: nil)
        let hiddenTicks = (0..<sample.length).filter { sample.attribute(.markdownHidden, at: $0, effectiveRange: nil) != nil }.count
        let wordFont = sample.attribute(.font, at: 3, effectiveRange: nil) as? NSFont
        log("MARKDOWN ```java``` -> hidden backticks \(hiddenTicks), word in code type \(wordFont?.isFixedPitch == true)")
        for (mode, appearance) in modes {
            NSApp.appearance = NSAppearance(named: appearance)
            try? await Task.sleep(for: .milliseconds(500))
            capture(window, to: output.appending(path: "notes-editing-\(mode).png"))
        }
        NSApp.appearance = NSAppearance(named: .aqua)
        window.makeFirstResponder(nil)
        model.selectedTaskID = nil
        try? await Task.sleep(for: .milliseconds(400))
    }

    /// Opens a work item in the large sheet, adds to its title, and saves with Return. Logs an `EDIT`
    /// line and saves `edit-work-item-light/dark.png`.
    private static func checkOpenInSheet(model: AppModel, window: NSWindow, output: URL) async {
        guard let project = model.projects.first,
              let task = model.tasks(forProject: project.id).first(where: { $0.notes.contains("Pick a photo") })
        else { return }
        model.destination = .project(project.id)
        model.projectTab = .workItems
        model.selectedTaskID = task.id
        try? await Task.sleep(for: .milliseconds(500))
        press("o", [.command])
        try? await Task.sleep(for: .milliseconds(900))
        guard let sheet = window.attachedSheet else {
            log("EDIT no sheet")
            return
        }
        for (mode, appearance) in modes {
            NSApp.appearance = NSAppearance(named: appearance)
            try? await Task.sleep(for: .milliseconds(500))
            capture(sheet, to: output.appending(path: "edit-work-item-\(mode).png"))
        }
        NSApp.appearance = NSAppearance(named: .aqua)
        func key(_ characters: String, code: UInt16 = 0) {
            for type in [NSEvent.EventType.keyDown, .keyUp] {
                if let event = NSEvent.keyEvent(
                    with: type, location: .zero, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                    windowNumber: sheet.windowNumber, context: nil, characters: characters,
                    charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code
                ) { sheet.sendEvent(event) }
            }
        }
        // The title is focused with its text selected: move to the end, then type.
        key(String(UnicodeScalar(NSDownArrowFunctionKey)!), code: 125)
        for character in " now" { key(String(character)) }
        key("\r", code: 36)
        try? await Task.sleep(for: .milliseconds(900))
        let saved = model.tasks.first { $0.id == task.id }?.title ?? ""
        log("EDIT ⌘O, typed, Return -> title '\(saved)', sheet open \(window.attachedSheet != nil)")
        model.selectedTaskID = nil
        try? await Task.sleep(for: .milliseconds(400))
    }

    /// Types a title into the New work item sheet and presses Return: the work item is created and
    /// the sheet closes. Logs a `CREATE` line.
    private static func checkReturnCreates(model: AppModel, window: NSWindow) async {
        model.beginNewTask()
        try? await Task.sleep(for: .milliseconds(900))
        guard let sheet = window.attachedSheet else {
            log("CREATE no sheet")
            return
        }
        let title = "Typed in the sheet"
        func key(_ characters: String, code: UInt16 = 0) {
            for type in [NSEvent.EventType.keyDown, .keyUp] {
                if let event = NSEvent.keyEvent(
                    with: type, location: .zero, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                    windowNumber: sheet.windowNumber, context: nil, characters: characters,
                    charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code
                ) { sheet.sendEvent(event) }
            }
        }
        for character in title { key(String(character)) }
        key("\r", code: 36)
        try? await Task.sleep(for: .milliseconds(900))
        let created = model.tasks.contains { $0.title == title }
        log("CREATE Return in the title -> created \(created), sheet open \(window.attachedSheet != nil)")
        if let task = model.tasks.first(where: { $0.title == title }) {
            model.taskPendingDeletion = nil
            model.deleteTask(task)
        }
        model.taskDraft = nil
        try? await Task.sleep(for: .milliseconds(400))
    }

    /// Opens ⌘K the way the menu does, logs what holds the keyboard, then searches a few queries.
    private static func checkSearch(model: AppModel, window: NSWindow, output: URL) async {
        NSApp.appearance = NSAppearance(named: .aqua)
        model.destination = .home
        try? await Task.sleep(for: .milliseconds(400))
        press("k", [.command])
        try? await Task.sleep(for: .milliseconds(600))
        log("SEARCH open: \(model.isSearching), first responder: \(window.firstResponder.map { "\(type(of: $0))" } ?? "none")")
        for (index, query) in ["about", "READ-3", "page about", "movers", "sprint", "launch content"].enumerated() {
            model.searchQuery = query
            try? await Task.sleep(for: .milliseconds(400))
            let found = model.searchAll(query)
            log("SEARCH '\(query)': projects \(found.projects.map(\.name)), tasks \(found.tasks.map { "\(model.identifier(of: $0)) \($0.title)" }), modules \(found.modules.map(\.name))")
            capture(window, to: output.appending(path: "search-\(index)-light.png"))
        }
        NSApp.appearance = NSAppearance(named: .darkAqua)
        model.searchQuery = "page"
        try? await Task.sleep(for: .milliseconds(500))
        capture(window, to: output.appending(path: "search-results-dark.png"))
        NSApp.appearance = NSAppearance(named: .aqua)
        model.isSearching = false
        try? await Task.sleep(for: .milliseconds(300))
    }

    /// Presses the navigation shortcuts through the main menu and logs what each one changed.
    private static func checkShortcuts(model: AppModel, window: NSWindow) async {
        guard model.projects.count > 2 else { return }
        model.destination = .project(model.projects[0].id)
        try? await Task.sleep(for: .milliseconds(500))
        let right = String(UnicodeScalar(UInt16(NSRightArrowFunctionKey)).map(Character.init) ?? " ")
        let left = String(UnicodeScalar(UInt16(NSLeftArrowFunctionKey)).map(Character.init) ?? " ")
        let name = { model.spaceProject?.name ?? "-" }
        press(right, [.command, .option], keyCode: 124)
        try? await Task.sleep(for: .milliseconds(800))
        log("SHORTCUT next project -> \(name())")
        press(left, [.command, .option], keyCode: 123)
        try? await Task.sleep(for: .milliseconds(800))
        log("SHORTCUT previous project -> \(name())")
        press("3", [.control])
        try? await Task.sleep(for: .milliseconds(800))
        log("SHORTCUT ⌃3 -> \(name())")
        press("n", [.command])
        try? await Task.sleep(for: .milliseconds(500))
        log("SHORTCUT new work item -> sheet \(model.taskDraft != nil)")
        model.taskDraft = nil
        try? await Task.sleep(for: .milliseconds(500))
        let before = sidebarWidth(model)
        press("s", [.command])
        try? await Task.sleep(for: .milliseconds(800))
        log("SHORTCUT toggle sidebar -> sidebar width \(before) -> \(sidebarWidth(model))")
        press("s", [.command])
        try? await Task.sleep(for: .milliseconds(800))
        log("SHORTCUT toggle sidebar again -> \(sidebarWidth(model))")
        model.destination = .home
        try? await Task.sleep(for: .milliseconds(500))
        model.destination = .project(model.projects[0].id)
        model.projectTab = .workItems
        try? await Task.sleep(for: .milliseconds(500))
        press("1", [.command])
        try? await Task.sleep(for: .milliseconds(400))
        log("SHORTCUT ⌘1 after Home -> \(model.projectTab)")
        model.selectedTaskID = model.tasks.first { $0.status == .todo }?.id
        try? await Task.sleep(for: .milliseconds(400))
        press("]", [.command])
        try? await Task.sleep(for: .milliseconds(400))
        log("SHORTCUT ⌘] with a task selected -> \(model.selectedTask.map { "\($0.status)" } ?? "-")")
        model.selectedTaskID = nil
    }

    /// Rename in place, the icon popover, and Manage Projects with an archived project, through the
    /// Project menu's shortcuts.
    private static func checkProjectMenu(model: AppModel, window: NSWindow, output: URL) async {
        guard model.projects.count > 2 else { return }
        NSApp.appearance = NSAppearance(named: .aqua)
        let first = model.projects[0]
        model.destination = .project(first.id)
        try? await Task.sleep(for: .milliseconds(600))
        press("r", [.control, .command])
        try? await Task.sleep(for: .milliseconds(500))
        log("PROJECTMENU ⌃⌘R -> renaming \(model.renamingProjectID == first.id)")
        capture(window, to: output.appending(path: "project-rename-light.png"))
        model.renamingProjectID = nil
        try? await Task.sleep(for: .milliseconds(300))
        press("i", [.control, .command])
        try? await Task.sleep(for: .milliseconds(700))
        log("PROJECTMENU ⌃⌘I -> icon popover \(model.iconEditorProjectID == first.id)")
        if let popover = NSApp.windows.first(where: { "\(type(of: $0))".contains("Popover") && $0.isVisible }) {
            capture(popover, to: output.appending(path: "project-icon-light.png"))
        }
        model.iconEditorProjectID = nil
        try? await Task.sleep(for: .milliseconds(400))

        let archived = model.projects[2]
        model.archiveProject(archived)
        try? await Task.sleep(for: .milliseconds(300))
        press("p", [.option, .command])
        try? await Task.sleep(for: .milliseconds(900))
        log("PROJECTMENU ⌥⌘P -> manage \(model.isManagingProjects), sidebar \(model.projects.map(\.name)), archived \(model.allProjects().filter(\.archived).map(\.name))")
        if let sheet = window.attachedSheet {
            capture(sheet, to: output.appending(path: "manage-projects-light.png"))
        } else {
            log("SNAPSHOT no manage projects sheet")
        }
        model.restoreProject(archived)
        try? await Task.sleep(for: .milliseconds(300))
        log("PROJECTMENU restore -> sidebar \(model.projects.map(\.name))")
        model.isManagingProjects = false
        try? await Task.sleep(for: .milliseconds(500))
        model.destination = .project(first.id)
        model.projectTab = .workItems
        log("PINS \(first.name) -> \(model.pinnedItems(forProject: first.id).map { "\($0.pin.kind)" })")
        model.defaults.set("modules", forKey: SettingKey.foldedSidebarSections)
        for (mode, appearance) in modes {
            NSApp.appearance = NSAppearance(named: appearance)
            try? await Task.sleep(for: .milliseconds(600))
            capture(window, to: output.appending(path: "sidebar-pins-dots-\(mode).png"))
        }
        model.defaults.set("", forKey: SettingKey.foldedSidebarSections)
        NSApp.appearance = NSAppearance(named: .aqua)
        await checkArcLayout(model: model, window: window, output: output)
        await checkAgentEdits(model: model)
        if let json = model.exportProjectJSON(first) {
            log("PROJECTMENU export one project -> \(json.components(separatedBy: "\"key\": ").count - 1) project key(s), \(json.count) bytes")
        }
    }

    /// Commands in ⌘K, renaming a task on its card, emoji icons, glass cards, the sidebar on the right,
    /// and the hidden sidebar peeking in.
    private static func checkArcLayout(model: AppModel, window: NSWindow, output: URL) async {
        guard let first = model.projects.first else { return }
        model.destination = .project(first.id)
        model.projectTab = .workItems
        try? await Task.sleep(for: .milliseconds(500))
        guard let task = model.tasks.first(where: { $0.status == .todo }) else { return }

        model.selectedTaskID = task.id
        model.isSearching = true
        model.searchQuery = "move in prog"
        try? await Task.sleep(for: .milliseconds(500))
        let found = PaletteCommand.available(in: model).filter { $0.matches(["move", "in", "prog"]) }
        log("COMMAND 'move in prog' -> \(found.map(\.title))")
        capture(window, to: output.appending(path: "command-bar-light.png"))
        model.isSearching = false
        found.first?.run(model)
        try? await Task.sleep(for: .milliseconds(400))
        log("COMMAND ran -> \(model.identifier(of: task)) now \(model.selectedTask.map { "\($0.status)" } ?? "-")")
        if let moved = model.selectedTask, let back = model.lanes.first(where: { $0.id == task.laneId }) {
            model.moveTask(moved.id, to: back, at: 0)
        }

        model.selectedTaskID = nil
        model.clickTitle(of: task)
        model.clickTitle(of: task)
        try? await Task.sleep(for: .milliseconds(500))
        log("RENAME click twice -> renaming \(model.renamingTaskID == task.id)")
        capture(window, to: output.appending(path: "task-rename-light.png"))
        model.renameTask(task, to: task.title + " (renamed)")
        try? await Task.sleep(for: .milliseconds(300))
        log("RENAME saved -> \(model.tasks.first { $0.id == task.id }?.title ?? "-")")
        log("HISTORY \(model.identifier(of: task)) -> \(model.history(of: task).map { "\($0.field): \($0.oldValue) -> \($0.newValue)" })")
        model.selectedTaskID = task.id
        try? await Task.sleep(for: .milliseconds(500))
        capture(window, to: output.appending(path: "task-panel-light.png"))
        model.renameTask(model.tasks.first { $0.id == task.id } ?? task, to: task.title)
        model.selectedTaskID = nil

        var emoji = first
        emoji.icon = "🚀"
        model.updateProject(emoji)
        model.defaults.set(CardStyle.glass.rawValue, forKey: SettingKey.cardStyle)
        for (mode, appearance) in modes {
            NSApp.appearance = NSAppearance(named: appearance)
            try? await Task.sleep(for: .milliseconds(600))
            capture(window, to: output.appending(path: "glass-cards-\(mode).png"))
        }
        model.defaults.set(CardStyle.solid.rawValue, forKey: SettingKey.cardStyle)
        model.updateProject(first)
        NSApp.appearance = NSAppearance(named: .aqua)
        model.isSidebarVisible = false
        try? await Task.sleep(for: .milliseconds(500))
        capture(window, to: output.appending(path: "sidebar-hidden-light.png"))
        model.isSidebarVisible = true
        try? await Task.sleep(for: .milliseconds(400))
    }

    /// Runs the bundled `openboard` command against this store, the way an agent would, and checks
    /// that the app shows the new task without being told.
    private static func checkAgentEdits(model: AppModel) async {
        guard let project = model.projects.first else { return }
        model.destination = .project(project.id)
        model.projectTab = .workItems
        try? await Task.sleep(for: .milliseconds(400))
        let cli = Bundle.main.bundleURL.appending(path: "Contents/Helpers/openboard")
        let process = Process()
        process.executableURL = cli
        process.arguments = ["--store", model.storePath, "add", project.key, "Added by an agent", "--status", "doing"]
        process.standardOutput = FileHandle.nullDevice
        do {
            try process.run()
            process.waitUntilExit()
        } catch {
            log("AGENT could not run \(cli.path): \(error.localizedDescription)")
            return
        }
        try? await Task.sleep(for: .milliseconds(1800))
        let shown = model.tasks.first { $0.title == "Added by an agent" }
        log("AGENT cli exit \(process.terminationStatus) -> app shows it: \(shown.map { "\(model.identifier(of: $0)) \($0.status)" } ?? "no")")
        guard let shown else { return }

        // Archive it, see it in the archive sheet, then restore it.
        model.selectedTaskID = shown.id
        try? await Task.sleep(for: .milliseconds(300))
        if let task = model.selectedTask { model.archiveTask(task) }
        try? await Task.sleep(for: .milliseconds(500))
        let archived = model.archivedTasks(forProject: project.id).contains { $0.id == shown.id }
        log("ARCHIVE menu -> off the board \(!model.tasks.contains { $0.id == shown.id }), in archive \(archived)")
        model.archiveProjectID = project.id
        try? await Task.sleep(for: .milliseconds(800))
        if let window = NSApp.windows.first(where: { $0.isVisible && $0.canBecomeMain }), let sheet = window.attachedSheet {
            capture(sheet, to: URL(fileURLWithPath: ProcessInfo.processInfo.environment["APP_SNAPSHOT"] ?? "/tmp")
                .appending(path: "archived-items-light.png"))
        } else {
            log("SNAPSHOT no archive sheet")
        }
        model.archiveProjectID = nil
        try? await Task.sleep(for: .milliseconds(400))
        model.restoreTask(shown)
        log("ARCHIVE restore -> back on the board \(model.tasks.contains { $0.id == shown.id })")
        model.deleteTask(shown)
    }

    /// Width of the sidebar, or 0 when it is hidden.
    private static func sidebarWidth(_ model: AppModel) -> Int {
        return model.isSidebarVisible ? Int(model.defaults.double(forKey: SettingKey.sidebarWidth)) : 0
    }

    /// Sends a key press through the main menu, as the keyboard would.
    static func press(_ key: String, _ modifiers: NSEvent.ModifierFlags, keyCode: UInt16 = 0) {
        // A real Shift key press carries the shifted character ("A" for ⇧⌘A).
        let typed = modifiers.contains(.shift) ? key.uppercased() : key
        // The app may not be frontmost while another app has focus; the visible main window still takes the key.
        guard let window = NSApp.keyWindow ?? NSApp.mainWindow ?? NSApp.windows.first(where: { $0.isVisible && $0.canBecomeMain }),
              let event = NSEvent.keyEvent(
                  with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: ProcessInfo.processInfo.systemUptime,
                  windowNumber: window.windowNumber, context: nil, characters: typed, charactersIgnoringModifiers: typed,
                  isARepeat: false, keyCode: keyCode
              )
        else { return }
        // AppKit updates menus before matching a real key press; SwiftUI refreshes its items then.
        func update(_ menu: NSMenu) {
            menu.delegate?.menuNeedsUpdate?(menu)
            menu.update()
            for item in menu.items { if let submenu = item.submenu { update(submenu) } }
        }
        NSApp.mainMenu.map(update)
        let handled = NSApp.mainMenu?.performKeyEquivalent(with: event) ?? false
        log("KEY \(modifiers.contains(.control) ? "⌃" : "")\(modifiers.contains(.option) ? "⌥" : "")\(modifiers.contains(.shift) ? "⇧" : "")\(modifiers.contains(.command) ? "⌘" : "")\(key): handled \(handled)")
    }

    /// Holds the sidebar halfway between the first two projects, so the shot shows both pages and the
    /// blended theme, then the second project after the slide settles.
    /// The "+" page past the last project, the New Project form with a theme, Cancel, and Create.
    private static func checkNewProject(model: AppModel, window: NSWindow, output: URL) async {
        guard let last = model.projects.last else { return }
        let pager = model.pager
        for (mode, appearance) in modes {
            NSApp.appearance = NSAppearance(named: appearance)
            model.destination = .project(last.id)
            try? await Task.sleep(for: .milliseconds(500))
            pager.pose(neighbor: SpacePager.draftID, side: 1, offset: -pager.width * 0.55)
            try? await Task.sleep(for: .milliseconds(400))
            capture(window, to: output.appending(path: "new-project-plus-\(mode).png"))
            pager.pose(neighbor: nil, side: 1, offset: 0)
            model.beginNewProject()
            try? await Task.sleep(for: .milliseconds(800))
            model.projectDraft?.name = "Garden Plans"
            model.projectDraft?.icon = "leaf"
            model.projectDraft?.color = "green"
            try? await Task.sleep(for: .milliseconds(300))
            capture(window, to: output.appending(path: "new-project-\(mode).png"))
            model.themeEditorProjectID = SpacePager.draftID
            try? await Task.sleep(for: .milliseconds(600))
            if var draft = model.projectDraft {
                draft.themeColors = ["#3FA34D", "#C9D84B"]
                draft.themeGrain = 30
                model.previewTheme(draft)
            }
            try? await Task.sleep(for: .milliseconds(500))
            capture(window, to: output.appending(path: "new-project-theme-\(mode).png"))
            model.themeEditorProjectID = nil
            try? await Task.sleep(for: .milliseconds(300))
            log("NEWPROJECT \(mode) key \(model.draftKey), page \(pager.currentID(model: model) ?? "-")")
            model.cancelNewProject()
            try? await Task.sleep(for: .milliseconds(900))
            log("NEWPROJECT \(mode) cancel -> draft \(model.projectDraft != nil), page \(model.spaceProject?.name ?? "-")")
        }
        NSApp.appearance = NSAppearance(named: .aqua)
        let before = model.projects.count
        model.beginNewProject()
        try? await Task.sleep(for: .milliseconds(800))
        model.projectDraft?.name = "Garden Plans"
        model.draftKeyEdited = true
        model.projectDraft?.key = "GRD"
        model.projectDraft?.themeColors = ["#3FA34D"]
        model.createDraftProject()
        try? await Task.sleep(for: .milliseconds(600))
        let made = model.spaceProject
        log("NEWPROJECT create -> projects \(before) -> \(model.projects.count), open \(made?.name ?? "-") \(made?.key ?? "-") \(made?.themeColors ?? []), draft \(model.projectDraft != nil)")
        capture(window, to: output.appending(path: "new-project-created-light.png"))
        if let made { model.deleteProject(made) }
        try? await Task.sleep(for: .milliseconds(400))
    }

    private static func captureSwipe(model: AppModel, window: NSWindow, output: URL) async {
        guard model.projects.count > 1 else { return }
        let pager = model.pager
        for (mode, appearance) in modes {
            NSApp.appearance = NSAppearance(named: appearance)
            model.destination = .project(model.projects[0].id)
            model.projectTab = .workItems
            try? await Task.sleep(for: .milliseconds(500))
            pager.pose(neighbor: model.projects[1].id, side: 1, offset: -pager.width * 0.5)
            try? await Task.sleep(for: .milliseconds(400))
            capture(window, to: output.appending(path: "swipe-halfway-\(mode).png"))
            pager.pose(neighbor: nil, side: 1, offset: 0)
            pager.show(model.projects[1].id, model: model)
            try? await Task.sleep(for: .milliseconds(110))
            capture(window, to: output.appending(path: "swipe-sliding-\(mode).png"))
            try? await Task.sleep(for: .milliseconds(800))
            capture(window, to: output.appending(path: "swipe-settled-\(mode).png"))
            if let project = model.spaceProject {
                model.editTheme(of: project)
                try? await Task.sleep(for: .milliseconds(900))
                capture(window, to: output.appending(path: "theme-editor-window-\(mode).png"))
                if let popover = NSApp.windows.first(where: { "\(type(of: $0))".contains("Popover") && $0.isVisible }) {
                    capture(popover, to: output.appending(path: "theme-editor-\(mode).png"))
                } else {
                    log("SNAPSHOT no theme editor popover")
                }
                model.themeEditorProjectID = nil
                try? await Task.sleep(for: .milliseconds(400))
            }
            if model.projects.count > 2 {
                pager.show(model.projects[2].id, model: model)
                try? await Task.sleep(for: .milliseconds(900))
                capture(window, to: output.appending(path: "swipe-third-\(mode).png"))
            }
        }
    }

    /// Drives drags through the board's drag controller and logs how far each landed card ends up from
    /// where the lifted card settled. More than a point shows as a jump on release.
    private static func checkDrops(model: AppModel, window: NSWindow, output: URL) async {
        guard let project = model.projects.first else { return }
        NSApp.appearance = NSAppearance(named: .aqua)
        model.destination = .project(project.id)
        model.projectTab = .workItems
        try? await Task.sleep(for: .milliseconds(800))
        guard let todo = model.lanes.first(where: { $0.status == .todo }),
              let doing = model.lanes.first(where: { $0.status == .doing })
        else { return }
        await checkDrop("across", from: todo, at: 0, to: doing, slot: 1, model: model, window: window, output: output)
        await checkDrop("within", from: todo, at: 0, to: todo, slot: 2, model: model, window: window, output: output)
        await checkDrop("cancel", from: todo, at: 1, to: nil, slot: 0, model: model, window: window, output: output)
    }

    private static func checkDrop(
        _ name: String, from source: Lane, at index: Int, to lane: Lane?, slot: Int,
        model: AppModel, window: NSWindow, output: URL
    ) async {
        let drag = model.boardDrag
        let cards = model.visibleTasks(in: source)
        guard cards.indices.contains(index), let start = drag.geometry.cards[cards[index].id] else {
            log("DROP \(name): no card")
            return
        }
        let task = cards[index]
        let grab = CGPoint(x: start.midX, y: start.midY)
        func destination() -> CGPoint {
            guard let lane, let laneFrame = drag.geometry.lanes[lane.id] else {
                return CGPoint(x: grab.x, y: window.frame.height + 200)
            }
            let others = model.visibleTasks(in: lane).filter { $0.id != task.id }
            let y = others.indices.contains(slot)
                ? (drag.geometry.cards[others[slot].id]?.minY ?? laneFrame.midY) + 4
                : laneFrame.maxY - 40
            return CGPoint(x: laneFrame.midX, y: y)
        }
        for step in 1...12 {
            let end = destination()
            let t = CGFloat(step) / 12
            let point = CGPoint(x: grab.x + (end.x - grab.x) * t, y: grab.y + (end.y - grab.y) * t)
            drag.update(task, location: point, start: grab, model: model)
            try? await Task.sleep(for: .milliseconds(40))
        }
        try? await Task.sleep(for: .milliseconds(400))
        drag.update(task, location: destination(), start: grab, model: model)
        try? await Task.sleep(for: .milliseconds(100))
        capture(window, to: output.appending(path: "drop-\(name)-1-held.png"))
        drag.end(task, model: model)
        let landing = drag.pointer.landing
        try? await Task.sleep(for: .milliseconds(90))
        capture(window, to: output.appending(path: "drop-\(name)-2-gliding.png"))
        try? await Task.sleep(for: .milliseconds(700))
        capture(window, to: output.appending(path: "drop-\(name)-3-landed.png"))
        let landed = drag.geometry.cards[task.id]?.origin
        let gap = landing.flatMap { landing in landed.map { hypot($0.x - landing.x, $0.y - landing.y) } }
        let lane = model.tasks.first { $0.id == task.id }.flatMap { moved in model.lanes.first { $0.id == moved.laneId } }
        log("DROP \(name): glide ended at \(landing.map { "\($0)" } ?? "-"), card at \(landed.map { "\($0)" } ?? "-"), "
            + "gap \(gap.map { String(format: "%.2f", $0) } ?? "-") pt, lane \(lane?.name ?? "-"), still dragging: \(model.dragging != nil)")
    }

    private static let modes: [(String, NSAppearance.Name)] = [("light", .aqua), ("dark", .darkAqua)]

    private struct SnapshotPage {
        let name: String
        let destination: Destination
        var tab: ProjectTab = .workItems
        var layout: WorkLayout = .kanban
        var selectsTask = false
        var dragsTask = false
        var searches = false
        var priorities: Set<Priority> = []
    }

    private static func captureSheets(
        window: NSWindow,
        output: URL,
        present: () -> Void,
        dismiss: () -> Void,
        name: (String) -> String
    ) async {
        for (mode, appearance) in modes {
            NSApp.appearance = NSAppearance(named: appearance)
            present()
            try? await Task.sleep(for: .milliseconds(900))
            if let sheet = window.attachedSheet {
                capture(sheet, to: output.appending(path: "\(name(mode)).png"))
            }
            dismiss()
            try? await Task.sleep(for: .milliseconds(500))
        }
    }

    /// A to-do card lifted over the first in-progress lane, so the shot shows both outlines.
    private static func sampleDrag(in model: AppModel) -> DraggedTask? {
        guard let lane = model.lanes.first(where: { $0.status == .doing }),
              let task = model.tasks.first(where: { $0.status == .todo && $0.projectId == lane.projectId })
        else { return nil }
        return DraggedTask(taskID: task.id, height: 96, target: DropTarget(laneID: lane.id, slot: 1))
    }

    private static func firstInProgressTask(in model: AppModel) -> TaskItem? {
        model.tasks.first { $0.status == .doing } ?? model.tasks.first
    }

    private static func capture(_ window: NSWindow, to url: URL) {
        guard let view = window.contentView?.superview ?? window.contentView,
              let bitmap = view.bitmapImageRepForCachingDisplay(in: view.bounds)
        else { return }
        view.cacheDisplay(in: view.bounds, to: bitmap)
        do {
            try bitmap.representation(using: .png, properties: [:])?.write(to: url)
            log("SNAPSHOT \(url.path)")
        } catch {
            log("SNAPSHOT failed \(url.path): \(error.localizedDescription)")
        }
    }

    /// Logs `WINDOW` with where the traffic lights sit: the close button's center from the window's
    /// top left, and the sidebar button's center, which should share its line.
    static func logLights(_ window: NSWindow, _ step: String) {
        guard let close = window.standardWindowButton(.closeButton), let superview = close.superview else { return }
        let frame = superview.convert(close.frame, to: nil)
        let height = window.frame.height
        var chain: [String] = []
        var view: NSView? = close
        while let current = view { chain.append("\(type(of: current)) \(Int(current.frame.minY)),\(Int(current.frame.height))\(current.isFlipped ? "f" : "")"); view = current.superview }
        log("WINDOW chain \(chain.joined(separator: " < "))")
        log("WINDOW \(step): close button center x \(Int(frame.midX)) y \(Int(height - frame.midY)) from the top left, hidden \(close.isHidden), toolbar \(window.toolbar != nil) style \(window.toolbarStyle.rawValue) restorable \(window.isRestorable)")
    }

    private static func log(_ line: String) {
        FileHandle.standardError.write(Data((line + "\n").utf8))
    }
}
#endif
