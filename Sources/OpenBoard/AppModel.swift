import AppKit
import OpenBoardCore
import SwiftUI

enum Destination: Hashable {
    case home
    case project(String)
}

enum ProjectTab: String, CaseIterable, Identifiable {
    case overview, workItems, modules, labels

    var id: Self { self }

    var title: String {
        switch self {
        case .overview: "Overview"
        case .workItems: "Board"
        case .modules: "Modules"
        case .labels: "Labels"
        }
    }
}

struct DraggedTask: Equatable {
    let taskID: String
    let height: CGFloat
    var target: DropTarget?
    /// Released: the lifted card is gliding home and the real card waits, unseen, in its final spot.
    var isLanding = false
}

/// The lane under a dragged card, and where the card would land among that lane's other cards.
struct DropTarget: Equatable {
    let laneID: String
    let slot: Int
}

/// What the work item sheet edits: a new work item before it exists, or an existing one opened from
/// the task panel (`editingTaskID`).
struct TaskDraft: Identifiable {
    let id = UUID()
    var projectID: String
    var laneID: String
    var title = ""
    var notes = ""
    var kind: TaskKind = .task
    var priority: Priority = .noPriority
    var labelIDs: Set<String> = []
    var dueDate: String?
    var moduleID: String?
    /// The work item when the editor opened; `nil` for a new one.
    var originalTask: TaskItem?
    var editingTaskID: String? { originalTask?.id }
}

extension TaskDraft {
    init(editing task: TaskItem) {
        self.init(
            projectID: task.projectId, laneID: task.laneId, title: task.title, notes: task.notes, kind: task.kind,
            priority: task.priority, labelIDs: Set(task.labelIds), dueDate: task.dueDate, moduleID: task.moduleId,
            originalTask: task
        )
    }
}

@Observable
final class AppModel {
    let store: ProjectStore
    let storePath: String
    var peerService: PeerService?
    var peerStatus = PeerStatus()
    let defaults: UserDefaults

    private(set) var projects: [Project] = []
    /// Lanes of the selected project, backlog first.
    private(set) var lanes: [Lane] = []
    private(set) var labels: [TaskLabel] = []
    private(set) var modules: [Module] = []
    /// Tasks of the selected project, or of every active project on Home.
    private(set) var tasks: [TaskItem] = []
    private var tasksByLane: [String: [TaskItem]] = [:]
    /// Sidebar pins of every active project.
    private(set) var pinsByProject: [String: [Pin]] = [:]

    var destination: Destination? = .home {
        didSet {
            guard destination != oldValue else { return }
            selectedTaskID = nil
            addingTaskInLaneID = nil
            clearFilters()
            if case .project(let id) = destination {
                defaults.set(id, forKey: SettingKey.lastProjectID)
                lastSpaceID = id
            }
            reloadTasks()
        }
    }
    var projectTab: ProjectTab = .workItems {
        didSet {
            guard projectTab != oldValue else { return }
            selectedTaskID = nil
            addingTaskInLaneID = nil
        }
    }
    var selectedTaskID: String? {
        didSet { if renamingTaskID != nil && renamingTaskID != selectedTaskID { renamingTaskID = nil } }
    }
    /// The task whose title is being edited in place on its card or row.
    var renamingTaskID: String?
    var addingTaskInLaneID: String?
    var dragging: DraggedTask?
    /// The task that was just dropped; its card skips the move animation for a moment.
    var settlingTaskID: String?
    @ObservationIgnored let boardDrag = BoardDrag()
    @ObservationIgnored let pager = SpacePager()
    /// The project the sidebar showed last, kept while Home is open.
    private var lastSpaceID: String?

    var priorityFilter: Set<Priority> = []
    var labelFilter: Set<String> = []
    var kindFilter: Set<TaskKind> = []
    var moduleFilter: String?

    var isSidebarVisible = true

    // Things that open over the window: the search bar, sheets, popovers, and prompts. Only one is
    // open at a time: opening one closes the rest (see `opened`), so ⌘K over the New work item sheet,
    // or ⌘N over search, swaps one for the other.

    var isSearching = false {
        didSet {
            if isSearching { opened(.search) } else { searchQuery = "" }
        }
    }
    var searchQuery = ""
    var taskDraft: TaskDraft? {
        didSet { if taskDraft != nil { opened(.newTask) } }
    }
    /// The project being set up on the sidebar's New Project page. Saved only by Create.
    var projectDraft: Project?
    /// Whether the key on the New Project page was typed rather than suggested from the name.
    var draftKeyEdited = false
    /// The project whose theme editor is open beside the sidebar.
    var themeEditorProjectID: String? {
        didSet { if themeEditorProjectID != nil { opened(.themeEditor) } }
    }
    /// The project whose name is being edited in place in the sidebar.
    var renamingProjectID: String?
    /// The project whose icon popover is open beside the sidebar.
    var iconEditorProjectID: String? {
        didSet { if iconEditorProjectID != nil { opened(.iconEditor) } }
    }
    var isManagingProjects = false {
        didSet { if isManagingProjects { opened(.manageProjects) } }
    }
    /// The list of all projects, a popover over the sidebar's bottom bar.
    var isShowingProjectList = false {
        didSet { if isShowingProjectList { opened(.projectList) } }
    }
    /// The project whose archived work items are listed in a sheet.
    var archiveProjectID: String? {
        didSet { if archiveProjectID != nil { opened(.archive) } }
    }
    var projectBeingEdited: Project? {
        didSet { if projectBeingEdited != nil { opened(.projectSettings) } }
    }
    var projectPendingDeletion: Project? {
        didSet { if projectPendingDeletion != nil { opened(.projectDeletion) } }
    }
    var laneBeingRenamed: Lane? {
        didSet { if laneBeingRenamed != nil { opened(.laneRename) } }
    }
    var lanePendingDeletion: Lane? {
        didSet { if lanePendingDeletion != nil { opened(.laneDeletion) } }
    }
    var taskPendingDeletion: TaskItem? {
        didSet { if taskPendingDeletion != nil { opened(.taskDeletion) } }
    }
    var moduleBeingEdited: Module? {
        didSet { if moduleBeingEdited != nil { opened(.moduleEditor) } }
    }
    var isCreatingModule = false {
        didSet { if isCreatingModule { opened(.newModule) } }
    }
    var errorMessage: String?
    var isSyncingGitHub = false
    var githubRevision = 0
    var projectSettingsShowsGitHub = false

    init(store: ProjectStore, storePath: String, defaults: UserDefaults) {
        self.store = store
        self.storePath = storePath
        self.defaults = defaults
        projects = attempt { try store.projects(includeArchived: false) } ?? []
        lastSpaceID = defaults.string(forKey: SettingKey.lastProjectID)
        if defaults.choice(SettingKey.launchPage, default: LaunchPage.lastProject) == .lastProject,
           let lastProject = defaults.string(forKey: SettingKey.lastProjectID),
           projects.contains(where: { $0.id == lastProject }) {
            destination = .project(lastProject)
        }
        reload()
        watchOutsideChanges()
    }

    @ObservationIgnored private var seenDataVersion: Int64 = 0

    /// The `openboard` command and agents write to the same store. Once a second, if another connection
    /// committed since the last look, reload, unless a card is being dragged or a title edited; those
    /// pick the change up on the next tick.
    private func watchOutsideChanges() {
        seenDataVersion = (try? store.dataVersion()) ?? 0
        Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                guard let self else { return }
                guard let version = try? self.store.dataVersion(), version != self.seenDataVersion else { continue }
                guard self.dragging == nil, self.renamingTaskID == nil, self.projectDraft == nil else { continue }
                self.seenDataVersion = version
                self.reload()
            }
        }
    }

    var selectedProject: Project? {
        guard case .project(let id) = destination else { return nil }
        return projects.first { $0.id == id }
    }

    /// The project whose page the sidebar shows, like the current Space in Arc. Home keeps the last one.
    var spaceID: String? {
        if case .project(let id) = destination { return id }
        if let lastSpaceID, projects.contains(where: { $0.id == lastSpaceID }) { return lastSpaceID }
        return projects.first?.id
    }

    var spaceProject: Project? {
        spaceID.flatMap(project(withID:))
    }

    /// The task panel shows beside the page while a work item is selected on the Board tab.
    var showsInspector: Bool {
        guard case .project = destination else { return false }
        return projectTab == .workItems && selectedTask != nil
    }

    func history(of task: TaskItem) -> [TaskChange] {
        (try? store.taskHistory(taskId: task.id)) ?? []
    }

    var selectedTask: TaskItem? {
        tasks.first { $0.id == selectedTaskID }
    }

    var backlogLane: Lane? {
        lanes.first { $0.status == .backlog }
    }

    var boardLanes: [Lane] {
        lanes.filter { $0.status != .backlog }
    }

    func tasks(in lane: Lane) -> [TaskItem] {
        tasksByLane[lane.id] ?? []
    }

    /// The lane's tasks that pass the filters; Done lanes also hide tasks finished before `doneCutoff`.
    func visibleTasks(in lane: Lane, doneCutoff: Int64? = nil) -> [TaskItem] {
        tasks(in: lane).filter { task in
            guard matchesFilters(task) else { return false }
            guard lane.status == .done, let doneCutoff, let completedAt = task.completedAt else { return true }
            return completedAt >= doneCutoff
        }
    }

    func project(of task: TaskItem) -> Project? {
        projects.first { $0.id == task.projectId }
    }

    func project(withID id: String) -> Project? {
        if id == SpacePager.draftID { return projectDraft }
        return projects.first { $0.id == id }
    }

    func identifier(of task: TaskItem) -> String {
        "\(project(of: task)?.key ?? "")-\(task.number)"
    }

    func lanes(forProject projectID: String) -> [Lane] {
        if projectID == selectedProject?.id { return lanes }
        return attempt { try store.lanes(projectId: projectID) } ?? []
    }

    func labels(forProject projectID: String) -> [TaskLabel] {
        if projectID == selectedProject?.id { return labels }
        return attempt { try store.labels(projectId: projectID) } ?? []
    }


    func tasks(forProject projectID: String) -> [TaskItem] {
        if projectID == selectedProject?.id { return tasks }
        return attempt { try store.tasks(projectId: projectID) } ?? []
    }

    func pins(forProject projectID: String) -> [Pin] {
        pinsByProject[projectID] ?? []
    }

    func pin(_ kind: PinKind, _ itemID: String) {
        attempt { try store.pinItem(kind: kind, itemId: itemID) }
        reloadPins()
    }

    func unpin(_ kind: PinKind, _ itemID: String) {
        attempt { try store.unpinItem(kind: kind, itemId: itemID) }
        reloadPins()
    }

    func movePin(_ pinID: String, to index: Int) {
        attempt { try store.movePin(id: pinID, index: UInt32(max(0, index))) }
        reloadPins()
    }

    /// Deleting a task or module drops its pin in the store, so this runs after every reload.
    func reloadPins() {
        var loaded: [String: [Pin]] = [:]
        for project in projects {
            let pins = (try? store.pins(projectId: project.id)) ?? []
            if !pins.isEmpty { loaded[project.id] = pins }
        }
        if loaded != pinsByProject { pinsByProject = loaded }
    }

    func modules(forProject projectID: String) -> [Module] {
        if projectID == selectedProject?.id { return modules }
        return attempt { try store.modules(projectId: projectID) } ?? []
    }

    func labels(of task: TaskItem) -> [TaskLabel] {
        let available = labels(forProject: task.projectId)
        return task.labelIds.compactMap { id in available.first { $0.id == id } }
    }

    func module(of task: TaskItem) -> Module? {
        task.moduleId.flatMap { id in modules(forProject: task.projectId).first { $0.id == id } }
    }

    func tasks(withLabel label: TaskLabel) -> [TaskItem] {
        tasks.filter { $0.labelIds.contains(label.id) }
    }

    func tasks(inModule module: Module) -> [TaskItem] {
        tasks.filter { $0.moduleId == module.id }
    }

    func reload() {
        githubRevision += 1
        projects = attempt { try store.projects(includeArchived: false) } ?? []
        reloadPins()
        if case .project(let id) = destination, !projects.contains(where: { $0.id == id }) {
            destination = .home
        }
        reloadTasks()
    }

    func reloadTasks() {
        switch destination {
        case .project(let id):
            lanes = attempt { try store.lanes(projectId: id) } ?? []
            labels = attempt { try store.labels(projectId: id) } ?? []
            modules = attempt { try store.modules(projectId: id) } ?? []
            tasks = attempt { try store.tasks(projectId: id) } ?? []
        case .home, nil:
            lanes = []
            labels = []
            modules = []
            tasks = projects.flatMap { project in attempt { try store.tasks(projectId: project.id) } ?? [] }
        }
        labelFilter = labelFilter.filter { id in labels.contains { $0.id == id } }
        if let moduleFilter, !modules.contains(where: { $0.id == moduleFilter }) { self.moduleFilter = nil }
        tasksByLane = Dictionary(grouping: tasks, by: \.laneId)
        if let selectedTaskID, !tasks.contains(where: { $0.id == selectedTaskID }) {
            self.selectedTaskID = nil
        }
    }

    /// Opens a task from anywhere (Home, search): its project's work items, with the task in the inspector.
    func open(_ task: TaskItem) {
        destination = .project(task.projectId)
        projectTab = .workItems
        clearFilters()
        selectedTaskID = task.id
    }

    // MARK: Filters

    var hasActiveFilters: Bool {
        !priorityFilter.isEmpty || !labelFilter.isEmpty || !kindFilter.isEmpty || moduleFilter != nil
    }

    func clearFilters() {
        priorityFilter = []
        labelFilter = []
        kindFilter = []
        moduleFilter = nil
    }

    func matchesFilters(_ task: TaskItem) -> Bool {
        if !priorityFilter.isEmpty, !priorityFilter.contains(task.priority) { return false }
        if !labelFilter.isEmpty, labelFilter.isDisjoint(with: task.labelIds) { return false }
        if !kindFilter.isEmpty, !kindFilter.contains(task.kind) { return false }
        if let moduleFilter, task.moduleId != moduleFilter { return false }
        return true
    }

    /// Shows the work items of one module or label.
    func showWorkItems(module: Module? = nil, label: TaskLabel? = nil) {
        clearFilters()
        moduleFilter = module?.id
        if let label { labelFilter = [label.id] }
        projectTab = .workItems
    }

    // MARK: Search

    func search(_ query: String) -> [TaskItem] {
        searchAll(query).tasks
    }

    /// Projects, work items, and modules across every active project. See `search.rs`.
    func searchAll(_ query: String) -> SearchResults {
        attempt { try store.search(query: query, limit: 40) }
            ?? SearchResults(projects: [], tasks: [], modules: [])
    }

    // MARK: Local updates
    // The loaded arrays are only written here and in `reload`, so the board's lane index stays in step.

    /// Shows a changed project (a theme preview) without saving it.
    func replaceLocally(_ project: Project) {
        guard let index = projects.firstIndex(where: { $0.id == project.id }) else { return }
        projects[index] = project
    }

    /// Takes the project order the store returned after a move.
    func replaceProjectsLocally(_ projects: [Project]) {
        self.projects = projects
    }

    /// Takes a saved task back from the store.
    func replaceLocally(_ task: TaskItem, at index: Int) {
        tasks[index] = task
        tasksByLane = Dictionary(grouping: tasks, by: \.laneId)
    }

    // MARK: One thing open at a time

    enum Presentation {
        case search, newTask, themeEditor, iconEditor, manageProjects, archive, projectSettings
        case projectDeletion, laneRename, laneDeletion, taskDeletion, moduleEditor, newModule, projectList
    }

    @ObservationIgnored private var isClosingPresentations = false

    /// Closes everything that's open over the window except `kept`, which just opened. (An error
    /// alert isn't closed: it reports something that already happened.)
    private func opened(_ kept: Presentation) {
        guard !isClosingPresentations else { return }
        isClosingPresentations = true
        defer { isClosingPresentations = false }
        if kept != .search { isSearching = false }
        if kept != .newTask { taskDraft = nil }
        if kept != .themeEditor { themeEditorProjectID = nil }
        if kept != .iconEditor { iconEditorProjectID = nil }
        if kept != .manageProjects { isManagingProjects = false }
        if kept != .archive { archiveProjectID = nil }
        if kept != .projectSettings { projectBeingEdited = nil }
        if kept != .projectDeletion { projectPendingDeletion = nil }
        if kept != .laneRename { laneBeingRenamed = nil }
        if kept != .laneDeletion { lanePendingDeletion = nil }
        if kept != .taskDeletion { taskPendingDeletion = nil }
        if kept != .moduleEditor { moduleBeingEdited = nil }
        if kept != .newModule { isCreatingModule = false }
        if kept != .projectList { isShowingProjectList = false }
    }

    /// Runs a store call. A failure is shown to the user (`errorMessage`) and returns nil, so callers
    /// only handle success. Internal, not private: the `AppModel+…` files use it too.
    @discardableResult
    func attempt<T>(_ operation: () throws -> T) -> T? {
        do {
            return try operation()
        } catch {
            errorMessage = error.userMessage
            return nil
        }
    }
}
