package io.github.mrbean56.lightcraftsync.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Share sends the clean picture; Export keeps the saved border and watermark. */
class ExportChoiceTest {
    private val saved = ExportChoice(
        format = "jpeg",
        dimensions = "small",
        quality = 80,
        watermark = true,
        border = true,
        borderRatio = "3:2",
        borderThickness = 25,
        borderColor = 0x102030,
    )

    @Test
    fun aSharedChoiceDropsTheBorderAndWatermarkAndKeepsTheRest() {
        val shared = saved.clean()
        assertFalse(shared.border)
        assertFalse(shared.watermark)
        assertEquals(saved.copy(border = false, watermark = false), shared)
    }

    @Test
    fun cleaningDoesNotTouchTheSavedChoice() {
        saved.clean()
        assertTrue(saved.border)
        assertTrue(saved.watermark)
    }
}
