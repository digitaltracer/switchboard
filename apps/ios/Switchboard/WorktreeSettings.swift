import SwiftUI
import SwitchboardKit

/// Settings › Worktrees: where new ones go, kept on the hub. Those that exist stay put.
struct WorktreeSettingsSection: View {
    @Environment(AppModel.self) private var model
    /// `sibling`, `herdr` or `folder`; nil until the hub has said.
    @State private var location: String?
    @State private var folder = ""
    /// The hub predates the setting.
    @State private var hubTooOld = false
    @State private var error: String?
    @FocusState private var typing: Bool

    var body: some View {
        if !hubTooOld {
            SectionHead("Worktrees")
            VStack(alignment: .leading, spacing: 0) {
                Note(text: "Agents work in the project’s own folder. When you ask for a new worktree, it goes here.").padding(.bottom, 4)
                row("sibling", "Next to the project", "~/work/app-fix-login, beside ~/work/app", first: true)
                row("herdr", "Herdr’s folder", "~/.herdr/worktrees/app/fix-login")
                row("folder", "Another folder", "app-fix-login, in a folder you type")
                if location == "folder" {
                    TextField("~/worktrees", text: $folder)
                        .font(Face.mono(14))
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .submitLabel(.done)
                        .focused($typing)
                        .onSubmit { save() }
                        .frame(minHeight: 44)
                        .padding(.leading, 34)
                        .accessibilityIdentifier("worktreeFolder")
                }
                if let error { Note(text: error, color: Ink.bad).padding(.vertical, 8) }
                Hairline()
            }
            .onChange(of: typing) { was, now in if was, !now { save() } }
            .task { await load() }
        }
    }

    private func row(_ id: String, _ title: String, _ detail: String, first: Bool = false) -> some View {
        Button {
            location = id
            if id == "folder", folder.isEmpty { typing = true } else { save() }
        } label: {
            RadioRow(title: title, on: location == id, offered: location != nil, first: first) { Note(text: detail) }
        }
        .buttonStyle(.plain)
        .disabled(location == nil)
        .accessibilityIdentifier("worktrees-\(id)")
        .accessibilityAddTraits(location == id ? .isSelected : [])
    }

    private func load() async {
        guard let hub = model.hub else { return }
        do {
            let s = try await hub.worktreeSettings()
            (location, folder) = (s.location, s.folder ?? "")
        } catch let e as HubError where e.code == "http_404" {
            hubTooOld = true
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func save() {
        guard let hub = model.hub, let location else { return }
        let path = folder.trimmingCharacters(in: .whitespacesAndNewlines)
        if location == "folder", path.isEmpty { return }
        Task {
            do {
                try await hub.setWorktreeSettings(.init(location: location, folder: location == "folder" ? path : nil))
                error = nil
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
