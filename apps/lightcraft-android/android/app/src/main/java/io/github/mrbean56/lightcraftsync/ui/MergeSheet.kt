package io.github.mrbean56.lightcraftsync.ui

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.mrbean56.lightcraftsync.core.DevelopControl
import io.github.mrbean56.lightcraftsync.core.SliderTrack
import org.json.JSONObject
import kotlin.math.roundToInt

/** The deghost choices of an HDR merge, as the engine names them. */
val mergeDeghosts = listOf("none" to "None", "low" to "Low", "medium" to "Medium", "high" to "High")

/** The panorama projections, as the engine names them. */
val mergeProjections = listOf(
    "auto" to "Auto",
    "spherical" to "Spherical",
    "cylindrical" to "Cylindrical",
    "perspective" to "Perspective",
)

/** A photo merge's options (Merge to HDR / Panorama), kept between launches. */
data class MergeOptions(
    /** HDR: align the frames before merging (handheld brackets). */
    val align: Boolean = true,
    /** HDR: `none`, `low`, `medium` or `high`. */
    val deghost: String = "none",
    /** Panorama: `auto`, `spherical`, `cylindrical` or `perspective`. */
    val projection: String = "auto",
    /** Panorama: 0–100 %, how far the edges bend to fill the frame. */
    val boundaryWarp: Int = 0,
    val fillEdges: Boolean = false,
    val autoCrop: Boolean = true,
    /** Both: Auto Settings on the result, and a collapsed stack with its sources. */
    val autoSettings: Boolean = true,
    val stack: Boolean = false,
) {
    /** The `merge.hdr` / `merge.panorama` parameters. */
    fun params(hdr: Boolean): String = JSONObject().put("autoSettings", autoSettings).put("stack", stack).apply {
        if (hdr) {
            put("align", align)
            put("deghost", deghost)
        } else {
            put("projection", projection)
            put("boundaryWarp", boundaryWarp)
            put("fillEdges", fillEdges)
            put("autoCrop", autoCrop)
        }
    }.toString()

    fun prefs(): String = JSONObject()
        .put("align", align).put("deghost", deghost)
        .put("projection", projection).put("boundaryWarp", boundaryWarp).put("fillEdges", fillEdges).put("autoCrop", autoCrop)
        .put("autoSettings", autoSettings).put("stack", stack)
        .toString()

    companion object {
        fun fromPrefs(text: String?): MergeOptions {
            val o = runCatching { JSONObject(text ?: "{}") }.getOrDefault(JSONObject())
            val d = MergeOptions()
            return MergeOptions(
                align = o.optBoolean("align", d.align),
                deghost = o.optString("deghost", d.deghost).takeIf { v -> mergeDeghosts.any { it.first == v } } ?: d.deghost,
                projection = o.optString("projection", d.projection).takeIf { v -> mergeProjections.any { it.first == v } } ?: d.projection,
                boundaryWarp = o.optInt("boundaryWarp", d.boundaryWarp).coerceIn(0, 100),
                fillEdges = o.optBoolean("fillEdges", d.fillEdges),
                autoCrop = o.optBoolean("autoCrop", d.autoCrop),
                autoSettings = o.optBoolean("autoSettings", d.autoSettings),
                stack = o.optBoolean("stack", d.stack),
            )
        }
    }
}

/**
 * Merge to HDR or Panorama, as the reference's sheets: the options (Auto Align and Deghost; the
 * projection, Boundary Warp, Fill Edges and Auto Crop), then Auto Settings and Create Stack, and
 * the button that starts the merge of the photos picked.
 */
@Composable
fun MergeSheet(vm: AppViewModel, hdr: Boolean, onDismiss: () -> Unit) {
    var page by remember { mutableStateOf<String?>(null) }
    // the sheet's own copy while it is open; a slider moving saves once its drag ends
    var o by remember { mutableStateOf(vm.mergeOptions) }
    fun set(next: MergeOptions) {
        o = next
        vm.saveMergeOptions(next)
    }
    val count = vm.selected.size
    LcSheet(onDismiss) {
        when (page) {
            "deghost" -> {
                SheetPageTitle("Deghost") { page = null }
                mergeDeghosts.forEach { (id, label) ->
                    RadioRow(label, o.deghost == id) {
                        set(o.copy(deghost = id))
                        page = null
                    }
                }
                Spacer(Modifier.height(12.dp))
            }
            "projection" -> {
                SheetPageTitle("Projection") { page = null }
                mergeProjections.forEach { (id, label) ->
                    RadioRow(label, o.projection == id) {
                        set(o.copy(projection = id))
                        page = null
                    }
                }
                Spacer(Modifier.height(12.dp))
            }
            else -> {
                SheetHeading(if (hdr) "Merge to HDR" else "Panorama")
                Text(
                    when (count) {
                        0, 1 -> "Select at least 2 photos to merge."
                        else -> if (hdr) "$count photos into one HDR photo" else "$count photos into one panorama"
                    },
                    color = Lc.textDim,
                    fontFamily = Inter,
                    fontSize = 14.sp,
                    modifier = Modifier.padding(start = 16.dp, end = 16.dp, bottom = 8.dp),
                )
                SheetDivider()
                if (hdr) {
                    SheetRow(LcIcon.GridJustified, "Auto Align", trailing = { LcSwitch(o.align) }) { set(o.copy(align = !o.align)) }
                    SheetRow(LcIcon.BeforeAfter, "Deghost", chevron = true, detail = mergeDeghosts.first { it.first == o.deghost }.second) { page = "deghost" }
                } else {
                    SheetRow(LcIcon.AngleGrid, "Projection", chevron = true, detail = mergeProjections.first { it.first == o.projection }.second) { page = "projection" }
                    Column(Modifier.padding(horizontal = 16.dp)) {
                        DevelopSlider(
                            DevelopControl(
                                "merge.boundaryWarp", "Boundary Warp", "", "",
                                0.0, 100.0, 0.0, 1.0, 0u, o.boundaryWarp.toDouble(), SliderTrack.Plain,
                            ),
                            onChange = { o = o.copy(boundaryWarp = it.roundToInt()) },
                            onFinished = { vm.saveMergeOptions(o) },
                            onReset = { set(o.copy(boundaryWarp = 0)) },
                        )
                    }
                    SheetRow(null, "Fill Edges", trailing = { LcSwitch(o.fillEdges) }) { set(o.copy(fillEdges = !o.fillEdges)) }
                    SheetRow(LcIcon.Crop, "Auto Crop", trailing = { LcSwitch(o.autoCrop) }) { set(o.copy(autoCrop = !o.autoCrop)) }
                }
                SheetDivider()
                SheetRow(LcIcon.SectionAuto, "Auto Settings", trailing = { LcSwitch(o.autoSettings) }) { set(o.copy(autoSettings = !o.autoSettings)) }
                SheetRow(LcIcon.PhotoStack, "Create Stack", trailing = { LcSwitch(o.stack) }) { set(o.copy(stack = !o.stack)) }
                SheetDivider()
                SheetRow(
                    null,
                    if (hdr) "Merge to HDR" else "Create Panorama",
                    enabled = count >= 2 && vm.merge == null,
                    trailing = {
                        MdIcon(MdIcon.Check, null, tint = if (count >= 2 && vm.merge == null) Lc.check else Lc.textDisabled)
                    },
                ) {
                    onDismiss()
                    vm.startMerge(if (hdr) "hdr" else "pano")
                }
                Spacer(Modifier.height(8.dp))
            }
        }
    }
}

/**
 * A merge running: how far it has come and what it is doing, which can't be dismissed but by
 * Cancel (the merge ends as cancelled and writes nothing).
 */
@Composable
fun MergeProgressDialog(vm: AppViewModel) {
    val m = vm.merge ?: return
    AlertDialog(
        onDismissRequest = {},
        containerColor = Lc.dialog,
        shape = RoundedCornerShape(5.dp),
        title = { Text(if (m.hdr) "Merging to HDR" else "Creating a panorama", fontFamily = Inter, color = Lc.text) },
        text = {
            Column {
                LinearProgressIndicator(
                    progress = { m.fraction },
                    modifier = Modifier.fillMaxWidth(),
                    color = Lc.selected,
                    trackColor = Lc.divider,
                )
                Spacer(Modifier.height(14.dp))
                Text(m.stage, color = Lc.textDim, fontFamily = Inter, fontSize = 14.sp)
            }
        },
        confirmButton = {
            TextButton(onClick = { vm.cancelMerge() }, enabled = !m.cancelling) {
                Text(if (m.cancelling) "Cancelling…" else "Cancel", fontFamily = Inter, color = Lc.selected)
            }
        },
    )
}
