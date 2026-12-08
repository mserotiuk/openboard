import AppKit
import SwiftUI

enum SettingsTab: String, CaseIterable {
    case general, appearance, sidebar, board, data, sync, icon
}

struct SettingsView: View {
    let model: AppModel?
    @AppStorage(SettingKey.settingsTab) private var tab: SettingsTab = .general

    var body: some View {
        TabView(selection: $tab) {
            GeneralSettings()
                .tabItem { Label("General", systemImage: "gearshape") }
                .tag(SettingsTab.general)
            AppearanceSettings()
                .tabItem { Label("Appearance", systemImage: "paintpalette") }
                .tag(SettingsTab.appearance)
            SidebarSettings()
                .tabItem { Label("Sidebar", systemImage: "sidebar.left") }
                .tag(SettingsTab.sidebar)
            BoardSettings()
                .tabItem { Label("Board", systemImage: "rectangle.split.3x1") }
                .tag(SettingsTab.board)
            DataSettings(model: model)
                .tabItem { Label("Data", systemImage: "externaldrive") }
                .tag(SettingsTab.data)
            if let model {
                PeerSettings(model: model)
                    .tabItem { Label("Sync", systemImage: "arrow.triangle.2.circlepath") }
                    .tag(SettingsTab.sync)
            }
            IconSettings()
                .tabItem { Label("Icon", systemImage: "app.dashed") }
                .tag(SettingsTab.icon)
        }
        .frame(width: 520)
        .fixedSize(horizontal: false, vertical: true)
    }
}

private struct GeneralSettings: View {
    @AppStorage(SettingKey.launchPage) private var launchPage: LaunchPage = .lastProject
    @AppStorage(SettingKey.newTaskPosition) private var newTaskPosition: NewTaskPosition = .bottom
    @AppStorage(SettingKey.confirmDeletes) private var confirmDeletes = true

    var body: some View {
        Form {
            Picker("Open at launch", selection: $launchPage) {
                ForEach(LaunchPage.allCases) { Text($0.title).tag($0) }
            }
            Picker("Add new tasks to the", selection: $newTaskPosition) {
                ForEach(NewTaskPosition.allCases) { Text($0.title).tag($0) }
            }
            Toggle("Ask before deleting tasks", isOn: $confirmDeletes)
        }
        .formStyle(.grouped)
    }
}

private struct SidebarSettings: View {
    @AppStorage(SettingKey.themeTint) private var tint: ThemeTint = .window
    @AppStorage(SettingKey.swipeBetweenProjects) private var swipes = true
    @AppStorage(SettingKey.sidebarShowsPlanning) private var showsPlanning = true
    @AppStorage(SettingKey.sidebarAutoHides) private var autoHides = true

    var body: some View {
        Form {
            Section {
                Toggle("Show the hidden sidebar when pointing at the left edge", isOn: $autoHides)
                Picker("Project theme", selection: $tint) {
                    ForEach(ThemeTint.allCases) { Text($0.title).tag($0) }
                }
                Toggle("Switch projects with a two-finger swipe", isOn: $swipes)
                Toggle("Show modules and labels", isOn: $showsPlanning)
            } footer: {
                Text("Each project has its own color, gradient, intensity, and grain in Project Settings. Pin tasks and modules to a project's page from their menus, and click a section title to fold it. Click a project's dot at the bottom of the sidebar, press ⌥⌘← or ⌥⌘→, or ⌃1 to ⌃9 to switch.")
                    .font(.caption)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
    }
}

private struct AppearanceSettings: View {
    @AppStorage(SettingKey.appearance) private var appearance: AppAppearance = .system
    @AppStorage(SettingKey.accent) private var accent: AccentChoice = .blue
    @AppStorage(SettingKey.density) private var density: CardDensity = .comfortable

    var body: some View {
        Form {
            Picker("Theme", selection: $appearance) {
                ForEach(AppAppearance.allCases) { Text($0.title).tag($0) }
            }
            .pickerStyle(.segmented)
            LabeledContent("Accent color") {
                HStack(spacing: 8) {
                    ForEach(AccentChoice.allCases) { choice in
                        Button {
                            accent = choice
                        } label: {
                            Circle()
                                .fill(choice.color.map { AnyShapeStyle($0.gradient) } ?? AnyShapeStyle(.tint))
                                .overlay {
                                    if choice == .system {
                                        Circle().strokeBorder(.white.opacity(0.7), lineWidth: 1).padding(5)
                                    }
                                }
                                .frame(width: 18, height: 18)
                                .overlay {
                                    if accent == choice {
                                        Circle().strokeBorder(.primary.opacity(0.8), lineWidth: 2).padding(-3)
                                    }
                                }
                        }
                        .buttonStyle(.plain)
                        .help(choice == .system ? "Use the system accent color" : choice.title)
                    }
                }
            }
            Picker("Card density", selection: $density) {
                ForEach(CardDensity.allCases) { Text($0.title).tag($0) }
            }
            .pickerStyle(.segmented)
            PageFrameSection()
        }
        .formStyle(.grouped)
    }
}

/// The frame around the page: on or off, its width and corners, and full screen.
private struct PageFrameSection: View {
    @AppStorage(SettingKey.pageFrame) private var showsFrame = true
    @AppStorage(SettingKey.pageFrameWidth) private var frameWidth = PageFrame.defaultWidth
    @AppStorage(SettingKey.pageCornerRadius) private var cornerRadius = PageFrame.defaultCornerRadius
    @AppStorage(SettingKey.pageFrameInFullScreen) private var inFullScreen: FullScreenFrame = .keep

    var body: some View {
        Section {
            Toggle("Frame around the page", isOn: $showsFrame)
            LabeledContent("Frame width") {
                HStack {
                    Slider(value: $frameWidth, in: PageFrame.widths, step: 1)
                        .frame(width: 160)
                    Text("\(Int(frameWidth)) pt")
                        .monospacedDigit()
                        .foregroundStyle(.secondary)
                        .frame(width: 40, alignment: .trailing)
                }
            }
            .disabled(!showsFrame)
            LabeledContent("Page corners") {
                HStack {
                    Slider(value: $cornerRadius, in: PageFrame.cornerRadii, step: 1)
                        .frame(width: 160)
                    Text("\(Int(cornerRadius)) pt")
                        .monospacedDigit()
                        .foregroundStyle(.secondary)
                        .frame(width: 40, alignment: .trailing)
                }
            }
            .disabled(!showsFrame)
            Picker("In full screen", selection: $inFullScreen) {
                ForEach(FullScreenFrame.allCases) { Text($0.title).tag($0) }
            }
            .disabled(!showsFrame)
        } header: {
            Text("Page frame")
        } footer: {
            Text("The page sits on a rounded card with the project’s theme around it. ⌥⌘F turns the frame on or off.")
                .font(.caption)
                .multilineTextAlignment(.leading)
                .frame(maxWidth: .infinity, alignment: .leading)
                .foregroundStyle(.secondary)
        }
    }
}

private struct IconSettings: View {
    @AppStorage(SettingKey.appIconLook) private var look: AppIconLook = .light

    var body: some View {
        Form {
            Section {
                Picker("Look", selection: $look) {
                    ForEach(AppIconLook.allCases) { Text($0.title).tag($0) }
                }
                .pickerStyle(.segmented)
                AppIconPicker(look: look)
            } header: {
                Text("App icon")
            } footer: {
                Text("The Dock icon changes right away and keeps its look in light and dark mode. Finder picks it up on the next build.")
                    .font(.caption)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
    }
}

private struct AppIconPicker: View {
    let look: AppIconLook
    @AppStorage(SettingKey.appIcon) private var appIcon: AppIconStyle = .standard

    var body: some View {
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 8), count: 5), spacing: 12) {
            ForEach(AppIconStyle.allCases) { style in
                Button {
                    appIcon = style
                } label: {
                    VStack(spacing: 6) {
                        AppIconTile(style: style, isDark: look.isDark)
                            .frame(width: 52, height: 52)
                            .shadow(color: .black.opacity(0.15), radius: 2, y: 1)
                            .padding(4)
                            .overlay {
                                if appIcon == style {
                                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                                        .strokeBorder(.tint, lineWidth: 2.5)
                                }
                            }
                        Text(style.title)
                            .font(.caption)
                            .foregroundStyle(appIcon == style ? .primary : .secondary)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(appIcon == style ? .isSelected : [])
            }
        }
        .padding(.vertical, 4)
    }
}

struct CardPropertyToggles: View {
    @AppStorage(SettingKey.showTaskID) private var showsID = true
    @AppStorage(SettingKey.showPriority) private var showsPriority = true
    @AppStorage(SettingKey.showLabels) private var showsLabels = true
    @AppStorage(SettingKey.showDueDate) private var showsDueDate = true
    @AppStorage(SettingKey.showModule) private var showsModule = true

    var body: some View {
        Toggle("Type and ID", isOn: $showsID)
        Toggle("Priority", isOn: $showsPriority)
        Toggle("Labels", isOn: $showsLabels)
        Toggle("Due date", isOn: $showsDueDate)
        Toggle("Module", isOn: $showsModule)
    }
}

private struct BoardSettings: View {
    @AppStorage(SettingKey.doneWindow) private var doneWindow: DoneWindow = .month
    @AppStorage(SettingKey.showBacklogColumn) private var showsBacklog = true
    @AppStorage(SettingKey.cardStyle) private var cardStyle: CardStyle = .glass

    var body: some View {
        Form {
            Section {
                Picker("Cards", selection: $cardStyle) {
                    ForEach(CardStyle.allCases) { Text($0.title).tag($0) }
                }
                .pickerStyle(.segmented)
            } footer: {
                Text("Liquid Glass cards let the project's theme show through the board.")
                    .font(.caption)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .foregroundStyle(.secondary)
            }
            Section("Show on cards") {
                CardPropertyToggles()
            }
            Section {
                Toggle("Show the Backlog as the first Kanban column", isOn: $showsBacklog)
            }
            Section {
                Picker("Done lanes show", selection: $doneWindow) {
                    ForEach(DoneWindow.allCases) { Text($0.title).tag($0) }
                }
            } footer: {
                Text("Older finished tasks stay in your data and in exports; they are only hidden from the board.")
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
    }
}

private struct DataSettings: View {
    let model: AppModel?
    @AppStorage(SettingKey.automaticBackups) private var automaticBackups = true
    @AppStorage(SettingKey.lastBackupAt) private var lastBackupAt: Double = 0

    var body: some View {
        Form {
            if let model {
                Section {
                    LabeledContent("Data file") {
                        Text(model.storePath)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                            .foregroundStyle(.secondary)
                    }
                    HStack {
                        Spacer()
                        Button("Show in Finder") {
                            NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: model.storePath)])
                        }
                    }
                }
                Section {
                    Toggle("Back up automatically every day", isOn: $automaticBackups)
                    LabeledContent("Last backup", value: lastBackupText)
                    HStack {
                        Spacer()
                        Button("Show Backups") {
                            let folder = Backups.folder(for: model.storePath)
                            try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
                            NSWorkspace.shared.open(folder)
                        }
                        Button("Back Up Now") { Backups.backUp(model: model) }
                    }
                } footer: {
                    Text("Backups are JSON exports kept next to your data. The newest \(Backups.kept) are kept.")
                        .foregroundStyle(.secondary)
                }
                Section {
                    HStack {
                        Text("Move your data to another Mac or keep a copy anywhere.")
                            .foregroundStyle(.secondary)
                        Spacer()
                        Button("Import…") { DataTransfer.importFile(into: model) }
                        Button("Export…") { DataTransfer.exportFile(from: model) }
                    }
                }
            } else {
                Text("Your data could not be opened.")
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
    }

    private var lastBackupText: String {
        guard lastBackupAt > 0 else { return "Never" }
        return Date(timeIntervalSince1970: lastBackupAt).formatted(date: .abbreviated, time: .shortened)
    }
}
