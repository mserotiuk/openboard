import OpenBoardCore
import SwiftUI

enum Board {
    static let laneWidth: CGFloat = 300
    static let minLaneWidth: CGFloat = 240
    static let laneSpacing: CGFloat = 12
    static let cardCorner: CGFloat = 8
    static let laneCorner: CGFloat = 12
    nonisolated static let space = "board"
    /// One curve for every board movement, so hover, drop, and reflow feel like one motion.
    static let motion = Animation.spring(duration: 0.28, bounce: 0.12)
}

struct StatusIcon: View {
    let status: TaskStatus

    var body: some View {
        Image(systemName: status.symbol)
            .foregroundStyle(status.color)
            .fontWeight(.semibold)
            .accessibilityLabel(status.title)
    }
}

struct DueChip: View {
    let dueDate: String
    let isDone: Bool

    private var isOverdue: Bool {
        !isDone && Day.isOverdue(dueDate)
    }

    var body: some View {
        Chip {
            Image(systemName: "calendar")
            Text(Day.label(for: dueDate))
        }
        .foregroundStyle(isOverdue ? AnyShapeStyle(.red) : AnyShapeStyle(.secondary))
    }
}

/// A board card: id, title, then a row of property chips. Which properties show is a display setting.
struct TaskCard: View {
    let task: TaskItem
    let identifier: String
    let labels: [TaskLabel]
    var module: Module?
    let isSelected: Bool
    /// In-place rename: the card shows a text field while `isRenaming`; a click on the title calls
    /// `onTitleClick`, and the field reports the new title (or `nil` for Escape) to `onRename`.
    var isRenaming = false
    var onTitleClick: (() -> Void)?
    var onRename: ((String?) -> Void)?
    @AppStorage(SettingKey.density) private var density: CardDensity = .comfortable
    @AppStorage(SettingKey.showTaskID) private var showsID = true
    @AppStorage(SettingKey.showPriority) private var showsPriority = true
    @AppStorage(SettingKey.showDueDate) private var showsDueDate = true
    @AppStorage(SettingKey.showLabels) private var showsLabels = true
    @AppStorage(SettingKey.showModule) private var showsModule = true
    @AppStorage(SettingKey.cardStyle) private var style: CardStyle = .glass
    @ViewState private var isHovered = false

    private var isDone: Bool {
        task.status == .done
    }

    private var priorityShown: Bool {
        showsPriority && task.priority != .noPriority
    }

    private var hasProperties: Bool {
        priorityShown
            || (showsDueDate && task.dueDate != nil)
            || (showsLabels && !labels.isEmpty)
            || (showsModule && module != nil)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: density.spacing) {
            if showsID {
                HStack(spacing: 6) {
                    KindIcon(kind: task.kind)
                    Text(identifier)
                        .font(.system(size: 11, weight: .medium).monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
            if isRenaming, let onRename {
                TitleField(title: task.title, font: .system(size: 13, weight: .medium), commit: onRename)
            } else {
                Text(task.title)
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(isDone ? .secondary : .primary)
                    .lineLimit(3)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                    .onTapGesture { onTitleClick?() }
                    .allowsHitTesting(onTitleClick != nil)
            }
            if hasProperties {
                FlowLayout(spacing: 4) {
                    if priorityShown {
                        Chip { PriorityIcon(priority: task.priority) }
                    }
                    if showsLabels {
                        if labels.count > 2 {
                            Chip {
                                Circle().fill(Palette.color(labels[0].color)).frame(width: 7, height: 7)
                                Text("\(labels.count) labels").foregroundStyle(.secondary)
                            }
                            .help(labels.map(\.name).joined(separator: ", "))
                        } else {
                            ForEach(labels, id: \.id) { LabelChip(label: $0) }
                        }
                    }
                    if showsModule, let module {
                        Chip {
                            Image(systemName: "shippingbox").foregroundStyle(.secondary)
                            Text(module.name).lineLimit(1).foregroundStyle(.secondary)
                        }
                        .help("Module: \(module.name)")
                    }
                    if showsDueDate, let dueDate = task.dueDate {
                        DueChip(dueDate: dueDate, isDone: isDone)
                    }
                }
            }
        }
        .padding(density.padding)
        .modifier(CardSurface(style: style, isSelected: isSelected, isHovered: isHovered))
        .contentShape(RoundedRectangle(cornerRadius: Board.cardCorner, style: .continuous))
        .onHover { isHovered = $0 }
        .animation(.easeOut(duration: 0.12), value: isHovered)
    }
}

/// Context menu for a task, shared by the board and the backlog.
struct TaskMenu: View {
    let model: AppModel
    let task: TaskItem

    var body: some View {
        let lanes = model.lanes(forProject: task.projectId)
        let labels = model.labels(forProject: task.projectId)
        Button("Rename") {
            model.selectedTaskID = task.id
            model.renamingTaskID = task.id
        }
        PinMenuItem(model: model, kind: .task, itemID: task.id, projectID: task.projectId)
        Divider()
        Picker("Status", selection: Binding(
            get: { task.laneId },
            set: { laneID in
                if let lane = lanes.first(where: { $0.id == laneID }) { model.moveTask(task.id, to: lane, at: 0) }
            }
        )) {
            ForEach(lanes, id: \.id) { lane in
                Label(lane.name, systemImage: lane.status.symbol).tag(lane.id)
            }
        }
        Picker("Priority", selection: Binding(get: { task.priority }, set: { model.setPriority($0, of: task) })) {
            ForEach(Priority.all, id: \.self) { Text($0.title).tag($0) }
        }
        Picker("Type", selection: Binding(get: { task.kind }, set: { kind in
            var edited = task
            edited.kind = kind
            model.save(edited, from: task)
        })) {
            ForEach(TaskKind.all, id: \.self) { Label($0.title, systemImage: $0.symbol).tag($0) }
        }
        if !labels.isEmpty {
            Menu("Labels") {
                ForEach(labels, id: \.id) { label in
                    Toggle(label.name, isOn: Binding(
                        get: { task.labelIds.contains(label.id) },
                        set: { _ in model.toggle(label, on: task) }
                    ))
                }
            }
        }
        Divider()
        Button("Copy ID") {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(model.identifier(of: task), forType: .string)
        }
        Divider()
        Button("Archive") { model.archiveTask(task) }
        Button("Delete Task…", role: .destructive) { model.requestDelete(task) }
    }
}

/// A one-line field that adds tasks to `lane` on Return and closes on Escape or when emptied and left.
struct NewTaskField: View {
    let model: AppModel
    let lane: Lane
    var cardStyle = true
    @ViewState private var title = ""
    @FocusState private var isFocused: Bool

    var body: some View {
        TextField("Task title", text: $title)
            .textFieldStyle(.plain)
            .font(.system(size: 13, weight: .medium))
            .focused($isFocused)
            .onSubmit {
                if model.addTask(titled: title, in: lane) { title = "" }
                isFocused = true
            }
            .onExitCommand { close() }
            .onChange(of: isFocused) { if !isFocused && title.isEmpty { close() } }
            .onAppear { isFocused = true }
            .padding(cardStyle ? 12 : 0)
            .background {
                if cardStyle {
                    RoundedRectangle(cornerRadius: Board.cardCorner, style: .continuous)
                        .fill(Color(nsColor: .controlBackgroundColor))
                }
            }
            .overlay {
                if cardStyle {
                    RoundedRectangle(cornerRadius: Board.cardCorner, style: .continuous)
                        .strokeBorder(.tint, lineWidth: 1.5)
                }
            }
    }

    private func close() {
        title = ""
        if model.addingTaskInLaneID == lane.id { model.addingTaskInLaneID = nil }
    }
}

/// A board card's background: solid with a hairline, or Liquid Glass (Settings > Board > Cards).
private struct CardSurface: ViewModifier {
    let style: CardStyle
    let isSelected: Bool
    let isHovered: Bool

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: Board.cardCorner, style: .continuous)
        switch style {
        case .solid:
            content
                .background(
                    shape
                        .fill(Color(nsColor: .controlBackgroundColor))
                        .shadow(color: .black.opacity(isHovered ? 0.10 : 0.04), radius: isHovered ? 4 : 1, y: 1)
                )
                .overlay(
                    shape.strokeBorder(
                        isSelected ? AnyShapeStyle(.tint) : AnyShapeStyle(.separator.opacity(isHovered ? 1 : 0.7)),
                        lineWidth: isSelected ? 1.5 : 1
                    )
                )
        case .glass:
            content
                .liquidGlass(in: shape, interactive: true)
                .overlay {
                    if isSelected { shape.strokeBorder(.tint, lineWidth: 1.5) }
                }
        }
    }
}

/// A task title edited in place. Return saves, Escape cancels, clicking elsewhere saves.
struct TitleField: View {
    let title: String
    let font: Font
    let commit: (String?) -> Void
    @ViewState private var text = ""
    @ViewState private var isDone = false
    @FocusState private var isFocused: Bool

    var body: some View {
        TextField("Title", text: $text, axis: .vertical)
            .textFieldStyle(.plain)
            .font(font)
            .lineLimit(1...4)
            .focused($isFocused)
            .onSubmit { finish(text) }
            .onExitCommand { finish(nil) }
            .onChange(of: isFocused) { if !isFocused { finish(text) } }
            .task {
                text = title
                try? await Task.sleep(for: .milliseconds(40))
                isFocused = true
            }
    }

    private func finish(_ value: String?) {
        guard !isDone else { return }
        isDone = true
        commit(value)
    }
}
