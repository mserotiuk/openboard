import AppKit
import OpenBoardCore
import SwiftUI

extension AppModel {
    func githubRepos(in projectID: String) -> [GitHubRepo] {
        _ = githubRevision
        return (try? store.githubRepos(projectId: projectID)) ?? []
    }

    func githubDetails(of task: TaskItem) -> GitHubTask? {
        _ = githubRevision
        return try? store.githubTask(taskId: task.id)
    }

    func issueURL(of task: TaskItem) -> URL? {
        guard let details = githubDetails(of: task), !details.missing,
              let repo = details.repo, let number = details.number else { return nil }
        return URL(string: "https://github.com/\(repo)/issues/\(number)")
    }

    func setGitHubRepo(_ repo: String?, for task: TaskItem) {
        if attempt({ try store.setTaskGithubRepo(taskId: task.id, repo: repo) }) != nil {
            githubRevision += 1
        }
    }

    func unlinkGitHubRepo(_ repo: String, from project: Project) {
        if attempt({ try store.unlinkGithubRepo(projectId: project.id, repo: repo) }) != nil {
            githubRevision += 1
        }
    }

    func setDefaultGitHubRepo(_ repo: String, in project: Project) {
        if attempt({ try store.setDefaultGithubRepo(projectId: project.id, repo: repo) }) != nil {
            githubRevision += 1
        }
    }

    func linkGitHubRepo(_ repo: String, to project: Project) async -> String? {
        let store = self.store
        let id = project.id
        do {
            _ = try await Task.detached { try store.linkGithubRepo(projectId: id, repo: repo, makeDefault: false) }.value
            githubRevision += 1
            return nil
        } catch {
            return error.userMessage
        }
    }

    func watchGitHub() async {
        guard !Launch.isTest else { return }
        while !Task.isCancelled {
            await syncGitHub(showErrors: false)
            do { try await Task.sleep(for: .seconds(300)) } catch { return }
        }
    }

    func syncGitHub(showErrors: Bool = true) async {
        guard !isSyncingGitHub else { return }
        isSyncingGitHub = true
        defer { isSyncingGitHub = false }
        let store = self.store
        do {
            let results = try await Task.detached(priority: .utility) { try store.syncGithub(projectId: nil) }.value
            if !results.isEmpty { reload() }
            if showErrors, let failed = results.first(where: { $0.error != nil }), let error = failed.error {
                errorMessage = "\(failed.repo): \(error)"
            }
        } catch {
            if showErrors { errorMessage = error.userMessage }
        }
    }
}
