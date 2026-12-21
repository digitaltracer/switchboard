package com.digitaltracer.switchboard.core

import com.digitaltracer.switchboard.api.models.AgentView
import com.digitaltracer.switchboard.api.models.SpaceView
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlinx.serialization.json.Json

/** The same cases, in the same words, as the iOS package's `PlaceTests`. */
class PlaceTest {
    private val json = Json { ignoreUnknownKeys = true }

    private fun open(text: String): List<SpaceView> = json.decodeFromString(text)

    private fun group(agents: List<AgentView>, open: List<SpaceView>, machine: String? = null) =
        AgentSpace.group(emptyList(), agents, emptyList(), open, machine, since = null)

    @Test
    fun aWorktreesNameComesFromThePromptsTellingWords() {
        for ((prompt, name) in listOf(
            "Fix the flaky retry test and tell me why it failed" to "fix-flaky-retry-test-tell",
            "What is this?" to "what",
            "Please, can you" to "please-can-you",
            "Überarbeite die Café-Seite\nsecond line" to "uberarbeite-die-cafe-seite",
            "" to "",
        )) assertEquals(name, WorktreeName.suggest(prompt))
    }

    @Test
    fun aTypedWorktreeNameIsMadeSafe() {
        for ((typed, name) in listOf(
            "Fix Login" to "fix-login",
            "feat/udp page" to "feat-udp-page",
            "--a..b--" to "a.-b",
            "don't stop" to "dont-stop",
            "v1.2.lock" to "v1.2",
            "日本" to "",
        )) assertEquals(name, WorktreeName.clean(typed))
        assertEquals(WorktreeName.MAX_LENGTH, WorktreeName.clean("x".repeat(80)).length)
    }

    @Test
    fun aSpaceWithNoAgentIsListedAndTakesOne() {
        val spaces = group(emptyList(), open("""
        [{"machine_id":"mac","space_id":"sp1","name":"code-reviews","folders":[
            {"path":"~/work/app","project_id":"app"},{"path":"~/notes"},{"path":"~/work/app","project_id":"app"}]}]
        """))
        val s = spaces.single()
        assertFalse(s.isEnded)
        assertEquals("sp1" to "code-reviews", s.spaceId to s.title)
        assertEquals(Offer.Yes to Offer.Yes, s.newAgent to s.rename)
        assertEquals(listOf("~/work/app", "~/notes"), s.folders.map { it.path })
    }

    @Test
    fun aListedSpaceJoinsItsAgentsAndTwoByOneNameStayAmbiguous() {
        val agent: AgentView = json.decodeFromString(
            """{"machine_id":"mac","name":"hc/search","herdr_session":"hc","agent_status":"idle","space":"atlas","space_id":"sp1"}""",
        )
        val one = """{"machine_id":"mac","space_id":"sp1","name":"atlas","folders":[]}"""
        val two = """{"machine_id":"mac","space_id":"sp2","name":"atlas","folders":[]}"""
        val joined = group(listOf(agent), open("[$one]")).single()
        assertEquals(1 to "sp1", joined.live.size to joined.spaceId)
        assertNull(group(listOf(agent), open("[$one,$two]")).single().spaceId)
        assertTrue(group(emptyList(), open("[$one]"), machine = "vps").isEmpty())
    }
}
