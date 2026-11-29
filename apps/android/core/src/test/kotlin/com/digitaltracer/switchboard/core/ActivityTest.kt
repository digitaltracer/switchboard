package com.digitaltracer.switchboard.core

import com.digitaltracer.switchboard.api.models.AgentView
import com.digitaltracer.switchboard.api.models.Agents
import com.digitaltracer.switchboard.api.models.Session
import kotlinx.serialization.json.Json
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ActivityTest {
    private val json = Json { ignoreUnknownKeys = true }

    private fun session(id: String, machine: String = "mac"): Session = json.decodeFromString("""
        {"id":"$id","label":"kraft-$id","project_id":"kraft","machine_id":"$machine","machine_status":"ready",
         "agent":"claude","lifecycle":"running","agent_status":"working","hook_failed":false,"revision":1,
         "created_at":0,"updated_at":0,"muted":false,"notifies":true,"pending_approvals":[]}
    """)

    private fun live(name: String, machine: String = "mac"): AgentView =
        json.decodeFromString("""{"machine_id":"$machine","name":"$name","agent_status":"working"}""")

    private val withActivity: Agents = json.decodeFromString("""
        {"agents": [], "ended": [],
         "activity": [{"machine_id":"mac","name":"crm/claude","line":"Ran cargo test","at":"2026-11-07T09:00:00Z"},
                      {"machine_id":"mac","name":"crm/w1:p2"},
                      {"machine_id":"mac","name":"sb-9f3c","session_id":"9f3c","line":"Tests pass."}],
         "activity_machines": ["mac"]}
    """)

    @Test
    fun tilesReadTheirLineFromActivity() {
        val lines = TileLines.of(withActivity)!!
        assertEquals(TileLines.Line.Known("Ran cargo test"), lines.line(HerdrSession.Agent.Live(live("crm/claude"))))
        assertEquals(TileLines.Line.Known("Tests pass."), lines.line(HerdrSession.Agent.Task(session("9f3c"))))
        assertEquals(TileLines.Line.Known(null), lines.line(HerdrSession.Agent.Live(live("crm/w1:p2"))), "no line yet means none, not a read")
        assertEquals(TileLines.Line.Unknown, lines.line(HerdrSession.Agent.Live(live("api/codex", machine = "vps"))), "an older runner's machine")
        assertEquals(TileLines.Line.Unknown, lines.line(HerdrSession.Agent.Task(session("0000", machine = "vps"))))
    }

    @Test
    fun anOlderHubGivesNoActivity() {
        assertNull(TileLines.of(json.decodeFromString("""{"agents":[],"ended":[]}""")))
    }

    @Test
    fun aTileOutsideActivityReadsItsConversationAtMostEvery30Seconds() {
        val pacer = FallbackPacer()
        assertTrue(pacer.due("a", 1_000))
        assertFalse(pacer.due("a", 6_000))
        assertTrue(pacer.due("b", 6_000), "each tile on its own")
        assertFalse(pacer.due("a", 30_999))
        assertTrue(pacer.due("a", 31_000))
    }

    @Test
    fun anAgentsTagIsItsModelsShortNameOrWhichAgentItIs() {
        assertEquals("Opus 5.5", AgentTag.short("claude-opus-5-5"))
        assertEquals("Sonnet 4.5", AgentTag.short("claude-sonnet-4-5-20250929"))
        assertEquals("Haiku 3.5", AgentTag.short("claude-3-5-haiku-20241022"))
        assertEquals("Opus 4.6", AgentTag.short("claude-opus-4-6[1m]"))
        assertEquals("GPT-5.5 Codex", AgentTag.short("gpt-5.5-codex"))
        assertEquals("GPT-6.2 Astra", AgentTag.short("gpt-6.2-astra"))
        assertEquals("o3", AgentTag.short("o3"))
        assertEquals("Claude", AgentTag.text(null, "claude"))
        assertEquals("Codex", AgentTag.text(null, "codex"))
        assertNull(AgentTag.text(null, "zsh"))
        assertEquals("Haiku 5.5", AgentTag.text("claude-haiku-5-5", "claude"))
    }

    @Test
    fun theModelComesWithTheActivity() {
        val list: Agents = json.decodeFromString("""
            {"agents": [], "ended": [],
             "activity": [{"machine_id":"mac","name":"hc/search","line":"Ran ls","model":"claude-opus-5-5"},
                          {"machine_id":"mac","name":"sb-1","session_id":"1","model":"gpt-5.5-codex"}],
             "activity_machines": ["mac"]}
        """)
        val lines = TileLines.of(list)!!
        assertEquals("claude-opus-5-5", lines.model(HerdrSession.Agent.Live(live("hc/search"))))
        assertEquals("gpt-5.5-codex", lines.model(HerdrSession.Agent.Task(session("1"))))
        assertNull(lines.model(HerdrSession.Agent.Live(live("hc/other"))))
    }
}
