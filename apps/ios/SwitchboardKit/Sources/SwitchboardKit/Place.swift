import Foundation

/// Which folder a new session works in. A worktree is made only when one is asked for.
public enum StartPlace: Equatable, Sendable {
    /// The project's own folder.
    case project
    /// Another checkout of the project, as a space lists it.
    case folder(String)
    /// A new worktree by this name, on a branch of the same name.
    case worktree(String)
}

/// A new worktree's name, which is its branch and the end of its folder's name.
public enum WorktreeName {
    public static let maxLength = 60
    static let words = 5
    static let filler: Set<String> = [
        "a", "an", "and", "are", "at", "be", "can", "could", "for", "from", "in", "is", "it", "its", "me", "my", "of",
        "on", "our", "please", "so", "that", "the", "then", "this", "to", "we", "with", "why", "you",
    ]

    /// What's typed, as the hub takes it: lowercase letters, digits, `-`, `_` and `.`, with
    /// anything else turned into a dash. Empty when nothing is left.
    public static func clean(_ text: String) -> String {
        let latin = text.folding(options: [.diacriticInsensitive, .caseInsensitive, .widthInsensitive], locale: Locale(identifier: "en_US_POSIX"))
        var out = ""
        for c in latin.lowercased().unicodeScalars {
            let keep = (c.value >= 97 && c.value <= 122) || (c.value >= 48 && c.value <= 57) || c == "_"
            if keep { out.unicodeScalars.append(c) } else if c == ".", out.last != "." { out += "." }
            else if c != "'", c != "’", out.last != "-" { out += "-" }
        }
        out = trimmed(String(trimmed(out).prefix(maxLength)))
        while out.hasSuffix(".lock") { out = trimmed(String(out.dropLast(5))) }
        return out
    }

    /// A name from the first telling words of a prompt: `fix-flaky-retry-test-tell`.
    public static func suggest(_ prompt: String) -> String {
        let first = prompt.split(whereSeparator: \.isNewline).first.map(String.init) ?? ""
        let all = first.split(whereSeparator: \.isWhitespace)
            .map { clean(String($0)).replacing(".", with: "-") }.filter { !$0.isEmpty }
        let telling = all.filter { !filler.contains($0) }
        return clean((telling.isEmpty ? all : telling).prefix(words).joined(separator: "-"))
    }

    private static func trimmed(_ s: String) -> String {
        s.trimmingCharacters(in: CharacterSet(charactersIn: "-_."))
    }
}
