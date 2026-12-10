package io.github.mrbean56.lightcraftsync.ui

import androidx.activity.compose.BackHandler
import androidx.compose.animation.Crossfade
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.remember

/** The library grid, or the editor when a photo is open; snackbars for both. */
@Composable
fun LightcraftRoot(vm: AppViewModel, onPickPhotos: () -> Unit, onPickFiles: () -> Unit, onCamera: () -> Unit) {
    val snackbar = remember { SnackbarHostState() }
    // kept here so the grid's scroll position survives a visit to the editor
    val grid = rememberLazyListState()
    LaunchedEffect(vm) {
        for (m in vm.messages) {
            val result = snackbar.showSnackbar(
                m.text,
                actionLabel = m.actionLabel,
                withDismissAction = m.actionLabel == null,
                duration = if (m.actionLabel != null) SnackbarDuration.Long else SnackbarDuration.Short,
            )
            if (result == SnackbarResult.ActionPerformed) m.action?.invoke()
        }
    }
    val editor = vm.editor
    // the library's message (and its Undo) stays with the library
    LaunchedEffect(editor != null) { if (editor != null) snackbar.currentSnackbarData?.dismiss() }
    // the editor fading out still needs the photo it showed
    val last = remember { arrayOfNulls<EditorState>(1) }
    if (editor != null) last[0] = editor
    BackHandler(enabled = editor != null) { vm.back() }
    Box {
        Crossfade(targetState = editor != null, label = "screen") { editing ->
            val ed = if (editing) vm.editor ?: last[0] else null
            if (ed == null) LibraryScreen(vm, snackbar, grid, onPickPhotos, onPickFiles, onCamera) else EditorScreen(vm, ed, snackbar)
        }
        if (vm.slideshow != null) Slideshow(vm)
        // picked / starred originals waiting for the person's OK on mobile data
        vm.pinPrompt?.let { prompt ->
            AlertDialog(
                onDismissRequest = { vm.answerPin(false) },
                title = { Text("Download on mobile data?", fontFamily = Inter) },
                text = {
                    Text(
                        "Download ${prompt.photos} photo(s) (${bytesText(prompt.bytes)}) on mobile data?",
                        color = Lc.textDim,
                        fontFamily = Inter,
                    )
                },
                confirmButton = {
                    TextButton(onClick = { vm.answerPin(true) }) { Text("Download", color = Lc.highlight, fontFamily = Inter) }
                },
                dismissButton = {
                    TextButton(onClick = { vm.answerPin(false) }) { Text("Wait for Wi-Fi", color = Lc.textDim, fontFamily = Inter) }
                },
            )
        }
    }
}
