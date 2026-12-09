import OpenBoardCore
import SwiftUI

/// The selected work item, in a panel on the right that sits on the window's themed background like the
/// sidebar, with its parts on Liquid Glass. Details edits the task; History lists every change.
struct TaskPanel: View {
    let model: AppModel
    let task: TaskItem
    @ViewState private var tab = Tab.details
    @AppStorage(SettingKey.themeTint) private var tint: ThemeTint = .window
    @Environment(\.colorScheme) private var systemScheme

    enum Tab: String, CaseIterable {
        case details = "Details"
        case history = "History"
    }

    static let width: CGFloat = 330

    var body: some View {
        VStack(spacing: 10) {
            HStack(spacing: 8) {
                GlassTabs(selection: $tab, options: Tab.allCases.map { ($0, $0.rawValue) })
                Button {
                    model.openInSheet(task)
                } label: {
                    Image(systemName: "arrow.up.left.and.arrow.down.right")
                        .font(.system(size: 11, weight: .semibold))
                        .frame(width: 26, height: 26)
                        .contentShape(Circle())
                        .liquidGlass(in: Circle(), interactive: true)
                }
                .buttonStyle(.plain)
                .focusEffectDisabled()
                .help("Open in a Larger Window (⌘O)")
                Button {
                    model.selectedTaskID = nil
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .semibold))
                        .frame(width: 26, height: 26)
                        .contentShape(Circle())
                        .liquidGlass(in: Circle(), interactive: true)
                }
                .buttonStyle(.plain)
                .focusEffectDisabled()
                .help("Close (Escape)")
            }
            .padding(.horizontal, 12)
            .padding(.top, 12)
            switch tab {
            case .details:
                // Kept across selections, not rebuilt per task: SwiftUI leaves a few observers behind
                // each time a text field or scroll view joins the window.
                TaskDetailView(model: model, task: task)
            case .history:
                TaskHistoryView(model: model, task: task)
            }
        }
        .frame(width: Self.width)
        .frame(maxHeight: .infinity, alignment: .top)
        .environment(\.colorScheme, model.spaceScheme(tint: tint) ?? systemScheme)
        .onExitCommand { model.selectedTaskID = nil }
    }
}

struct TaskDetailView: View {
    let model: AppModel
    let task: TaskItem
    @ViewState private var draft: TaskItem
    /// Title and notes save when you pause, press Return, click ✓, or leave the field, not per key.
    @ViewState private var pendingTextSave: Task<Void, Never>?
    /// How long typing must pause before the title or notes save on their own.
    private static let typingPause = Duration.seconds(2)

    init(model: AppModel, task: TaskItem) {
        self.model = model
        self.task = task
        _draft = State(initialValue: task)
    }

    private var lanes: [Lane] {
        model.lanes(forProject: task.projectId)
    }

    private var labels: [TaskLabel] {
        model.labels(forProject: task.projectId)
    }

    var body: some View {
        ScrollViewReader { proxy in
            details
                .onChange(of: task.id) { proxy.scrollTo(Self.top, anchor: .top) }
        }
    }

    private var showsGitHub: Bool {
        !model.githubRepos(in: task.projectId).isEmpty || model.githubDetails(of: task)?.repo != nil
    }

    private var gitHubRepository: some View {
        let repos = model.githubRepos(in: task.projectId)
        let details = model.githubDetails(of: task)
        let selected = details?.repo
        return PropertyRow("GitHub", symbol: "arrow.triangle.branch", isLast: true, wraps: true) {
            GlassPicker("GitHub Repository", selection: Binding(
                get: { selected }, set: { model.setGitHubRepo($0, for: task) }
            )) {
                Text("Local only").tag(String?.none)
                ForEach(repos, id: \.repo) { repo in Text(repo.repo).tag(Optional(repo.repo)) }
                if let selected, !repos.contains(where: { $0.repo == selected }) {
                    Text("\(selected) (unlinked)").tag(Optional(selected))
                }
            } current: {
                Text(selected ?? "Local only")
                    .foregroundStyle(Color(nsColor: .labelColor))
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(selected ?? "Stored only in OpenBoard")
            }
            .disabled(model.isSyncingGitHub)
            if let url = model.issueURL(of: task), let number = details?.number {
                Link("#\(number)", destination: url)
                    .help("Open issue #\(number) in GitHub")
            }
        }
        .foregroundStyle(Color(nsColor: .labelColor))
    }

    private func gitHubComments(_ comments: [GitHubComment]) -> some View {
        GlassGroup {
            VStack(alignment: .leading, spacing: 10) {
                Text("GitHub Comments").font(.subheadline.weight(.semibold))
                ForEach(comments, id: \.id) { comment in
                    VStack(alignment: .leading, spacing: 3) {
                        HStack {
                            Text(comment.author).fontWeight(.semibold)
                            Spacer()
                            if let date = ISO8601DateFormatter().date(from: comment.createdAt) {
                                Text(date, style: .date).foregroundStyle(Color(nsColor: .secondaryLabelColor))
                            }
                        }
                        .font(.caption)
                        Text(verbatim: comment.body).font(.callout).textSelection(.enabled)
                    }
                }
            }
            .padding(12)
            .foregroundStyle(Color(nsColor: .labelColor))
        }
    }

    private static let top = "top"
    private static let titleFont = NSFont.systemFont(
        ofSize: NSFont.preferredFont(forTextStyle: .title3).pointSize, weight: .semibold
    )

    private var details: some View {
        ScrollView {
            VStack(spacing: 10) {
                GlassGroup {
                    VStack(alignment: .leading, spacing: 8) {
                        breadcrumb
                        HStack(alignment: .firstTextBaseline, spacing: 8) {
                            PlainTextField(
                                placeholder: "Title", text: $draft.title, font: Self.titleFont, wraps: true,
                                onSubmit: saveText, onEndEditing: saveText
                            )
                            if isTitleUnsaved { SaveTextButton(action: saveText) }
                        }
                    }
                    .padding(12)
                }

                GlassGroup {
                    VStack(spacing: 0) {
                        PropertyRow("Status", symbol: "circle.dashed") {
                            GlassPicker("Status", selection: laneSelection) {
                                ForEach(lanes, id: \.id) { lane in
                                    Label(lane.name, systemImage: lane.status.symbol).tag(lane.id)
                                }
                            } current: {
                                if let lane = lanes.first(where: { $0.id == task.laneId }) {
                                    Label(lane.name, systemImage: lane.status.symbol)
                                }
                            }
                        }
                        PropertyRow("Type", symbol: "square.grid.2x2") {
                            GlassPicker("Type", selection: $draft.kind) {
                                ForEach(TaskKind.all, id: \.self) { kind in
                                    Label(kind.title, systemImage: kind.symbol).tag(kind)
                                }
                            } current: {
                                Label(draft.kind.title, systemImage: draft.kind.symbol)
                            }
                        }
                        PropertyRow("Priority", symbol: "cellularbars") {
                            GlassPicker("Priority", selection: $draft.priority) {
                                ForEach(Priority.all, id: \.self) { Text($0.title).tag($0) }
                            } current: {
                                Text(draft.priority.title)
                            }
                        }
                        PropertyRow("Labels", symbol: "tag", wraps: true) { labelEditor }
                        PropertyRow("Due date", symbol: "calendar") {
                            GlassDatePicker(day: $draft.dueDate)
                        }
                        PropertyRow("Module", symbol: "shippingbox", isLast: !showsGitHub) {
                            let modules = model.modules(forProject: task.projectId)
                            GlassPicker("Module", selection: $draft.moduleId) {
                                Text("None").tag(String?.none)
                                ForEach(modules, id: \.id) { Text($0.name).tag(Optional($0.id)) }
                            } current: {
                                Text(modules.first { $0.id == draft.moduleId }?.name ?? "None")
                            }
                        }
                        if showsGitHub { gitHubRepository }
                    }
                }

                GlassGroup {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text("Notes")
                                .font(.subheadline.weight(.semibold))
                            Spacer()
                            if draft.notes != task.notes { SaveTextButton(action: saveText) }
                        }
                        .frame(minHeight: 24)
                        // Live Preview: the line being edited shows its Markdown, the rest shows formatted.
                        MarkdownEditor(text: $draft.notes, placeholder: "Add notes…") { isFocused in
                            if !isFocused { saveText() }
                        }
                        .frame(minHeight: 150)
                    }
                    .padding(12)
                }

                if let comments = model.githubDetails(of: task)?.comments, !comments.isEmpty {
                    gitHubComments(comments)
                }

                GlassGroup {
                    VStack(spacing: 6) {
                        LabeledContent("Created", value: Self.timestamp(task.createdAt))
                        if let updated = model.history(of: task).first?.at, updated > task.createdAt + 1000 {
                            LabeledContent("Updated", value: Self.timestamp(updated))
                        }
                        if let completedAt = task.completedAt {
                            LabeledContent("Completed", value: Self.timestamp(completedAt))
                        }
                    }
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .padding(12)
                }
            }
            .padding(.horizontal, 12)
            .padding(.bottom, 12)
            .id(Self.top)
        }
        .scrollIndicators(.never)
        // Menus, switches, and dates save at once (with any typing so far); typing saves after a pause.
        .onChange(of: draft) {
            var others = draft
            others.title = task.title
            others.notes = task.notes
            if others != task { saveText() } else { saveTextAfterPause() }
        }
        .onDisappear(perform: saveText)
        // Edits from elsewhere (the board, an agent) show here. Words typed but not saved yet stay.
        .onChange(of: task) { old, new in
            // Another work item selected: save this one's typing, then show the new one.
            if old.id != new.id {
                saveText(from: old)
                // Stop editing the title, so typing doesn't carry on into the next item's.
                if let window = NSApp.keyWindow, (window.firstResponder as? NSTextView)?.isFieldEditor == true {
                    window.makeFirstResponder(nil)
                }
                draft = new
                return
            }
            var next = new
            if draft.title != old.title { next.title = draft.title }
            if draft.notes != old.notes { next.notes = draft.notes }
            if next != draft { draft = next }
        }
    }

    /// The store trims titles, so a trailing space being typed isn't an unsaved change.
    private var isTitleUnsaved: Bool {
        draft.title.trimmingCharacters(in: .whitespacesAndNewlines) != task.title
    }

    private func saveTextAfterPause() {
        pendingTextSave?.cancel()
        let edited = draft
        pendingTextSave = Task {
            try? await Task.sleep(for: Self.typingPause)
            guard !Task.isCancelled else { return }
            model.save(edited, from: task)
        }
    }

    private func saveText() {
        saveText(from: task)
    }

    private func saveText(from original: TaskItem) {
        pendingTextSave?.cancel()
        pendingTextSave = nil
        model.save(draft, from: original)
    }

    private var breadcrumb: some View {
        HStack(spacing: 6) {
            if let project = model.project(of: task) {
                ProjectTile(icon: project.icon, size: 16)
                Text(project.name)
                Image(systemName: "chevron.right")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.tertiary)
            }
            Text(model.identifier(of: task))
                .monospacedDigit()
            Spacer()
            Button {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(model.identifier(of: task), forType: .string)
            } label: {
                Image(systemName: "doc.on.doc")
            }
            .glassButton(circle: true)
            .controlSize(.mini)
            .help("Copy ID")
        }
        .font(.caption.weight(.medium))
        .foregroundStyle(.secondary)
    }

    private var labelEditor: some View {
        HStack(spacing: 6) {
            let selected = model.labels(of: task)
            if selected.isEmpty {
                Text("None").foregroundStyle(.secondary)
            } else {
                FlowLayout(spacing: 4) {
                    ForEach(selected, id: \.id) { LabelChip(label: $0) }
                }
            }
            Menu {
                ForEach(labels, id: \.id) { label in
                    Toggle(label.name, isOn: Binding(
                        get: { task.labelIds.contains(label.id) },
                        set: { _ in model.toggle(label, on: task) }
                    ))
                }
                if !labels.isEmpty { Divider() }
                Button("Manage Labels…") { model.projectBeingEdited = model.project(of: task) }
            } label: {
                Image(systemName: "plus").font(.system(size: 10, weight: .semibold))
            }
            .glassMenu(circle: true)
            .controlSize(.small)
            .fixedSize()
            .help("Add or remove labels")
        }
        .padding(.vertical, 6)
    }

    private var laneSelection: Binding<String> {
        Binding(
            get: { task.laneId },
            set: { laneID in
                if let lane = lanes.first(where: { $0.id == laneID }) { model.moveTask(task.id, to: lane, at: 0) }
            }
        )
    }



    static func timestamp(_ millis: Int64) -> String {
        Date(timeIntervalSince1970: Double(millis) / 1000).formatted(date: .abbreviated, time: .shortened)
    }
}

/// Every change to the task, newest first: what changed, from what, to what, and when.
struct TaskHistoryView: View {
    let model: AppModel
    let task: TaskItem

    var body: some View {
        let changes = model.history(of: task)
        ScrollView {
            if changes.isEmpty {
                ContentUnavailableView("No Changes Yet", systemImage: "clock.arrow.circlepath",
                                       description: Text("Edits to this work item show here."))
                    .padding(.top, 40)
            } else {
                LazyVStack(spacing: 8) {
                    ForEach(Array(changes.enumerated()), id: \.offset) { _, change in
                        GlassGroup { ChangeRow(change: change) }
                    }
                }
                .padding(.horizontal, 12)
                .padding(.bottom, 12)
            }
        }
        .scrollIndicators(.never)
    }
}

private struct ChangeRow: View {
    let change: TaskChange

    private var symbol: String {
        switch change.field {
        case let field where field.hasPrefix("GitHub:"): "arrow.triangle.branch"
        case "created": "plus.circle"
        case "title": "textformat"
        case "notes": "text.alignleft"
        case "status": "circle.dashed"
        case "type": "square.grid.2x2"
        case "priority": "cellularbars"
        case "due date": "calendar"
        case "module": "shippingbox"
        case "labels": "tag"
        case "archived": "archivebox"
        case "restored": "arrow.uturn.backward"
        default: "pencil"
        }
    }

    private var title: String {
        change.field == "created" ? "Created" : change.field.prefix(1).uppercased() + change.field.dropFirst()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: symbol)
                    .foregroundStyle(.secondary)
                    .frame(width: 16)
                Text(title)
                    .font(.subheadline.weight(.semibold))
                Spacer()
                Text(TaskDetailView.timestamp(change.at))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if change.field == "created" {
                Text("In \(change.newValue)")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else if change.field == "archived" || change.field == "restored" {
                EmptyView()
            } else {
                VStack(alignment: .leading, spacing: 3) {
                    value(change.oldValue, isOld: true)
                    HStack(alignment: .firstTextBaseline, spacing: 4) {
                        Image(systemName: "arrow.turn.down.right")
                            .font(.caption)
                            .foregroundStyle(.tertiary)
                        value(change.newValue, isOld: false)
                    }
                }
                .font(.callout)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func value(_ text: String, isOld: Bool) -> some View {
        Text(text.isEmpty ? "None" : text)
            .lineLimit(change.field.hasPrefix("GitHub:") ? nil : (change.field == "notes" ? 4 : 2))
            .textSelection(.enabled)
            .foregroundStyle(isOld ? .secondary : .primary)
            .strikethrough(isOld && !text.isEmpty, color: .secondary)
            .italic(text.isEmpty)
    }
}

/// A rounded Liquid Glass group, like the sidebar's controls.
struct GlassGroup<Content: View>: View {
    @ViewBuilder let content: () -> Content

    var body: some View {
        content()
            .frame(maxWidth: .infinity, alignment: .leading)
            .liquidGlass(in: RoundedRectangle(cornerRadius: 14, style: .continuous))
    }
}

/// Details and History as a glass track with a sliding selection, like the sidebar's glass controls.
/// A menu picker drawn as a glass capsule showing the current value. The options are a regular picker
/// inside the menu, so they keep their checkmarks and keyboard handling.
private struct GlassPicker<Value: Hashable, Options: View, Current: View>: View {
    let title: String
    @Binding var selection: Value
    @ViewBuilder let options: () -> Options
    @ViewBuilder let current: () -> Current

    init(
        _ title: String, selection: Binding<Value>,
        @ViewBuilder options: @escaping () -> Options, @ViewBuilder current: @escaping () -> Current
    ) {
        self.title = title
        _selection = selection
        self.options = options
        self.current = current
    }

    var body: some View {
        Menu {
            Picker(title, selection: $selection) { options() }
                .pickerStyle(.inline)
                .labelsHidden()
        } label: {
            HStack(spacing: 5) {
                current()
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 8, weight: .bold))
                    .foregroundStyle(.secondary)
            }
        }
        .glassMenu()
        .controlSize(.small)
        .accessibilityLabel(title)
    }
}

/// ✓ beside a title or notes with unsaved typing.
private struct SaveTextButton: View {
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: "checkmark")
                .font(.system(size: 10, weight: .bold))
        }
        .glassButton(prominent: true)
        .controlSize(.small)
        .help("Save")
        .transition(.scale.combined(with: .opacity))
    }
}

/// A property line in the task panel: icon and name on the left, its control on the right.
private struct PropertyRow<Control: View>: View {
    let title: String
    let symbol: String
    var isLast = false
    var wraps = false
    @ViewBuilder let control: () -> Control

    init(
        _ title: String, symbol: String, isLast: Bool = false, wraps: Bool = false,
        @ViewBuilder control: @escaping () -> Control
    ) {
        self.title = title
        self.symbol = symbol
        self.isLast = isLast
        self.wraps = wraps
        self.control = control
    }

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: symbol)
                .foregroundStyle(.secondary)
                .frame(width: 18)
            Text(title)
                .fixedSize(horizontal: wraps, vertical: false)
            Spacer(minLength: 8)
            control()
                .labelsHidden()
                .pickerStyle(.menu)
                .fixedSize(horizontal: !wraps, vertical: true)
        }
        .padding(.horizontal, 12)
        .frame(minHeight: 38)
        .overlay(alignment: .bottom) {
            if !isLast { Divider().padding(.leading, 38) }
        }
    }
}
