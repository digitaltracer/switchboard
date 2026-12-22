package com.digitaltracer.switchboard.core

import com.digitaltracer.switchboard.api.models.Transcript
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue
import kotlinx.serialization.json.Json

/** The same cases, in the same words, as the iOS package's `PictureTests`. */
class PictureTest {
    private val json = Json { ignoreUnknownKeys = true }
    private val picture = """{"id":"9-0-ab","media_type":"image/png","bytes":10,"width":4,"height":3}"""

    private fun page(text: String): Transcript = json.decodeFromString(text)

    private val call = """{"id":"t1","kind":"tool","text":"Read x.png","done":false,"failed":false}"""
    private val result = """{"id":"t1","kind":"tool","output":"[image]","done":true,"failed":false,"images":[$picture]}"""

    @Test
    fun aResultsPicturesJoinItsCallAndTheWorkItWasPartOf() {
        val c = Conversation.of(page("""{"start":0,"end":10,"items":[$call]}"""))
            .append(page("""{"start":10,"end":20,"items":[$result]}"""), askedAfter = 10)
        assertEquals(listOf("9-0-ab"), c.items.single().images?.map { it.id })
        val work = Turns.entries(c.items).first() as Turns.Entry.Work
        assertEquals(listOf<Int?>(4), work.images.map { it.width })
    }

    @Test
    fun aPagesPicturesWaitForTheirCallOnAnEarlierPage() {
        val c = Conversation.of(page("""{"start":10,"end":20,"items":[$result]}"""))
        assertTrue(c.items.isEmpty())
        val joined = c.prepend(page("""{"start":0,"end":10,"items":[$call]}"""), askedBefore = 10).items.single()
        assertTrue(joined.done && joined.images?.size == 1)
    }
}
