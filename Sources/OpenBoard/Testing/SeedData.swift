#if TEST_TOOLS
// Included by ./build.sh --test-tools.
import OpenBoardCore

enum SeedData {
    private struct Seed {
        let title: String
        var priority: Priority = .noPriority
        var due: Int?
        var notes = ""
        var labels: [String] = []
        var kind: TaskKind = .task
        var module: String?
        var inSprint = false
    }

    private struct Planning {
        var modules: [String: Module] = [:]
    }

    static func fillIfEmpty(_ store: ProjectStore) throws {
        guard try store.projects(includeArchived: true).isEmpty else { return }

        let website = try store.createProject(name: "Personal Website")
        _ = try store.updateProject(project: copy(website) {
            $0.key = "WEB"; $0.icon = "globe"; $0.themeColors = ["#6E5BF0", "#C45BD8"]; $0.themeGrain = 25
        })
        _ = try store.createLane(projectId: website.id, name: "Review", status: .doing)
        let labels = [
            "Design": try store.createLabel(projectId: website.id, name: "Design", color: "pink"),
            "Bug": try store.createLabel(projectId: website.id, name: "Bug", color: "red"),
            "Content": try store.createLabel(projectId: website.id, name: "Content", color: "teal"),
        ]
        let planning = Planning(modules: [
            "Launch": try store.createModule(projectId: website.id, name: "Launch",
                                             description: "Everything the site needs before it goes public."),
            "Portfolio": try store.createModule(projectId: website.id, name: "Portfolio",
                                                description: "Case studies and project pages."),
            "Blog": try store.createModule(projectId: website.id, name: "Blog", description: "Posts, RSS, and the newsletter."),
        ])
        try fill(website, in: store, labels: labels, planning: planning, [
            .backlog: [
                Seed(title: "Dark mode for the blog", labels: ["Design"], kind: .feature, module: "Blog"),
                Seed(title: "Newsletter sign-up form", priority: .low, kind: .feature, module: "Blog"),
                Seed(title: "Write a post about the move to Rust", due: 12, labels: ["Content"], module: "Blog"),
            ],
            .todo: [
                Seed(title: "Fix the HTTPS redirect loop", priority: .urgent, due: -2, labels: ["Bug"], kind: .bug,
                     module: "Launch", inSprint: true),
                Seed(title: "Draft three case studies for the portfolio", priority: .medium, due: 5, labels: ["Content"],
                     module: "Portfolio", inSprint: true),
                Seed(title: "Compress hero images", priority: .low, kind: .improvement, module: "Launch", inSprint: true),
            ],
            .doing: [
                Seed(title: "Write the About page", priority: .high, due: 0,
                     notes: "Short bio, photo, and **links** to past work.\n\n- [x] Draft the bio\n- [ ] Pick a photo\n- Link the _portfolio_ and set `og:image`\n\n```yaml\nname: Release\non:\n  push:\n    tags: [\"v*\"]  # every version tag\n```", labels: ["Content"], module: "Launch", inSprint: true),
            ],
            .done: [
                Seed(title: "Pick a font pairing", labels: ["Design"], module: "Launch", inSprint: true),
                Seed(title: "Sketch the homepage layout", labels: ["Design", "Content"], kind: .feature, module: "Launch",
                     inSprint: true),
            ],
        ])
        guard let review = try store.lanes(projectId: website.id).first(where: { $0.name == "Review" }) else { return }
        let contact = try store.createTask(laneId: review.id, title: "Contact page copy", atTop: false)
        if let content = labels["Content"] {
            _ = try store.setTaskLabels(taskId: contact.id, labelIds: [content.id])
        }
        _ = try store.pinItem(kind: .task, itemId: contact.id)
        if let launch = planning.modules["Launch"] {
            _ = try store.pinItem(kind: .module, itemId: launch.id)
        }

        let reading = try store.createProject(name: "Reading List")
        _ = try store.updateProject(project: copy(reading) {
            $0.key = "READ"; $0.icon = "book"; $0.themeColors = ["#3D8BF2", "#5FD3C6"]
        })
        try fill(reading, in: store, labels: [:], planning: Planning(), [
            .backlog: [Seed(title: "“Thinking in Systems”"), Seed(title: "“The Mom Test”")],
            .todo: [Seed(title: "Notes on “Deep Work”", priority: .medium, due: 1)],
            .doing: [Seed(title: "Finish “Shape Up”")],
            .done: [Seed(title: "“The Pragmatic Programmer”")],
        ])

        let move = try store.createProject(name: "Apartment Move")
        _ = try store.updateProject(project: copy(move) {
            $0.key = "HOME"; $0.icon = "house"; $0.themeColors = ["#F2A65A", "#E8736B"]; $0.themeMode = .dark
        })
        try fill(move, in: store, labels: [:], planning: Planning(), [
            .todo: [Seed(title: "Book the movers", priority: .high, due: 3), Seed(title: "Change mailing address", due: 14)],
            .backlog: [Seed(title: "Return the old keys")],
        ])
    }

    private static func copy(_ project: Project, _ change: (inout Project) -> Void) -> Project {
        var copy = project
        change(&copy)
        return copy
    }

    private static func fill(
        _ project: Project,
        in store: ProjectStore,
        labels: [String: TaskLabel],
        planning: Planning,
        _ seeds: [TaskStatus: [Seed]]
    ) throws {
        let lanes = try store.lanes(projectId: project.id)
        for status in [TaskStatus.backlog, .todo, .doing, .done] {
            guard let lane = lanes.first(where: { $0.status == status }) else { continue }
            for seed in seeds[status] ?? [] {
                var task = try store.createTask(laneId: lane.id, title: seed.title, atTop: false)
                task.priority = seed.priority
                task.dueDate = seed.due.map(Day.string(daysFromToday:))
                task.notes = seed.notes
                task.kind = seed.kind
                task.moduleId = seed.module.flatMap { planning.modules[$0]?.id }
                _ = try store.updateTask(task: task)
                let ids = seed.labels.compactMap { labels[$0]?.id }
                if !ids.isEmpty {
                    _ = try store.setTaskLabels(taskId: task.id, labelIds: ids)
                }
            }
        }
    }
}
#endif
