package com.digitaltracer.switchboard.core

import java.text.Normalizer

/** Which folder a new session works in. A worktree is made only when one is asked for. */
sealed interface StartPlace {
    /** The project's own folder. */
    data object Project : StartPlace

    /** Another checkout of the project, as a space lists it. */
    data class Folder(val path: String) : StartPlace

    /** A new worktree by this name, on a branch of the same name. */
    data class Worktree(val name: String) : StartPlace
}

/** A new worktree's name, which is its branch and the end of its folder's name. */
object WorktreeName {
    const val MAX_LENGTH = 60
    private const val WORDS = 5
    private val filler = setOf(
        "a", "an", "and", "are", "at", "be", "can", "could", "for", "from", "in", "is", "it", "its", "me", "my", "of",
        "on", "our", "please", "so", "that", "the", "then", "this", "to", "we", "with", "why", "you",
    )

    /**
     * What's typed, as the hub takes it: lowercase letters, digits, `-`, `_` and `.`, with
     * anything else turned into a dash. Empty when nothing is left.
     */
    fun clean(text: String): String {
        val latin = Normalizer.normalize(text, Normalizer.Form.NFKD).replace(Regex("\\p{M}+"), "").lowercase()
        val out = StringBuilder()
        for (c in latin) {
            when {
                c in 'a'..'z' || c in '0'..'9' || c == '_' -> out.append(c)
                c == '.' && out.lastOrNull() != '.' -> out.append(c)
                c != '\'' && c != '’' && out.lastOrNull() != '-' -> out.append('-')
            }
        }
        var name = trimmed(trimmed(out.toString()).take(MAX_LENGTH))
        while (name.endsWith(".lock")) name = trimmed(name.dropLast(5))
        return name
    }

    /** A name from the first telling words of a prompt: `fix-flaky-retry-test-tell`. */
    fun suggest(prompt: String): String {
        val first = prompt.lineSequence().firstOrNull { it.isNotEmpty() }.orEmpty()
        val all = first.split(Regex("\\s+")).map { clean(it).replace('.', '-') }.filter { it.isNotEmpty() }
        return clean(all.filter { it !in filler }.ifEmpty { all }.take(WORDS).joinToString("-"))
    }

    private fun trimmed(s: String) = s.trim('-', '_', '.')
}
