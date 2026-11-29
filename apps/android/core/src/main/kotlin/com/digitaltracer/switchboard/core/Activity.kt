package com.digitaltracer.switchboard.core

import com.digitaltracer.switchboard.api.models.Agents

/**
 * Where home tiles get their last line: the hub's activity list for machines it covers, else
 * the agent's conversation, read at most every [FallbackPacer.INTERVAL_MS].
 */
class TileLines private constructor(
    private val machines: Set<String>,
    private val bySession: Map<String, String?>,
    private val byAgent: Map<String, String?>,
    /** The model of each agent's last reply, as its log names it. */
    private val modelBySession: Map<String, String> = emptyMap(),
    private val modelByAgent: Map<String, String> = emptyMap(),
) {
    sealed interface Line {
        /** From the activity list; null when the agent has said nothing yet. */
        data class Known(val line: String?) : Line
        /** Its machine can't say, or the hub is older: read the conversation. */
        data object Unknown : Line
    }

    fun line(agent: HerdrSession.Agent): Line = when (agent) {
        is HerdrSession.Agent.Task ->
            if (agent.session.machineId in machines) Line.Known(bySession[agent.session.id]) else Line.Unknown
        is HerdrSession.Agent.Live ->
            if (agent.agent.machineId in machines) Line.Known(byAgent["${agent.agent.machineId}/${agent.agent.name}"]) else Line.Unknown
        is HerdrSession.Agent.Ended -> Line.Known(null)
    }

    /** The model of the agent's last reply, when its machine said. */
    fun model(agent: HerdrSession.Agent): String? = when (agent) {
        is HerdrSession.Agent.Task -> modelBySession[agent.session.id]
        is HerdrSession.Agent.Live -> modelByAgent["${agent.agent.machineId}/${agent.agent.name}"]
        is HerdrSession.Agent.Ended -> null
    }

    companion object {
        /** Null when the hub sent no activity, as older hubs don't. */
        fun of(list: Agents): TileLines? {
            val activity = list.activity ?: return null
            return TileLines(
                machines = list.activityMachines.orEmpty().toSet(),
                bySession = activity.filter { it.sessionId != null }.associate { it.sessionId!! to it.line },
                byAgent = activity.associate { "${it.machineId}/${it.name}" to it.line },
                modelBySession = activity.mapNotNull { a -> a.sessionId?.let { s -> a.model?.let { s to it } } }.toMap(),
                modelByAgent = activity.mapNotNull { a -> a.model?.let { "${a.machineId}/${a.name}" to it } }.toMap(),
            )
        }
    }
}

/** When each tile last read its conversation, so one activity doesn't cover reads it at most every [INTERVAL_MS]. */
class FallbackPacer {
    private val last = mutableMapOf<String, Long>()

    /** Whether tile [id] may read now; if so, the read counts from [nowMs]. */
    fun due(id: String, nowMs: Long = System.currentTimeMillis()): Boolean {
        val at = last[id]
        if (at != null && nowMs - at < INTERVAL_MS) return false
        last[id] = nowMs
        return true
    }

    companion object {
        const val INTERVAL_MS = 30_000L
    }
}

/** The small tag beside an agent: its model's short name, else which agent it is. */
object AgentTag {
    /** `claude-opus-5-5` reads `Opus 5.5`, `gpt-5.5-codex` reads `GPT-5.5 Codex`; anything else as is. */
    fun short(model: String): String {
        val id = model.substringBefore('[')
        if (id.startsWith("claude-")) {
            var parts = id.removePrefix("claude-").split('-')
            // A dated id ends in its release day, e.g. `-20251001`.
            if (parts.last().length == 8 && parts.last().all { it.isDigit() }) parts = parts.dropLast(1)
            val family = parts.firstOrNull { p -> !p.all { it.isDigit() } } ?: return id
            val version = parts.filter { p -> p.all { it.isDigit() } }.joinToString(".")
            return listOf(family.replaceFirstChar { it.uppercase() }, version).filter { it.isNotEmpty() }.joinToString(" ")
        }
        if (id.startsWith("gpt-")) {
            val parts = id.removePrefix("gpt-").split('-')
            return (listOf("GPT-${parts.first()}") + parts.drop(1).map { p -> p.replaceFirstChar { it.uppercase() } }).joinToString(" ")
        }
        return id
    }

    /** What the tag says: the model when known, else `Claude` or `Codex`, else nothing. */
    fun text(model: String?, kind: String?): String? {
        if (!model.isNullOrEmpty()) return short(model)
        return when (kind) {
            "claude", "claude-code" -> "Claude"
            "codex" -> "Codex"
            else -> null
        }
    }
}

/** Its agent, as Herdr or the session says: `claude` or `codex`. */
val HerdrSession.Agent.agentKind: String?
    get() = when (this) {
        is HerdrSession.Agent.Task -> session.agent
        is HerdrSession.Agent.Live -> agent.kind
        is HerdrSession.Agent.Ended -> agent.kind
    }
