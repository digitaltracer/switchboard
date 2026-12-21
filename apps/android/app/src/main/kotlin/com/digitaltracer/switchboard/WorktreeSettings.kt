package com.digitaltracer.switchboard

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.unit.dp
import com.digitaltracer.switchboard.api.models.WorktreeSettingsView
import com.digitaltracer.switchboard.core.HubError
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch

/** Settings › Worktrees: where new ones go, kept on the hub. Those that exist stay put. */
@Composable
fun WorktreeSettingsSection(model: AppModel) {
    val scope = rememberCoroutineScope()
    // `sibling`, `herdr` or `folder`; null until the hub has said.
    var location by remember { mutableStateOf<String?>(null) }
    var folder by remember { mutableStateOf("") }
    // The hub predates the setting.
    var hubTooOld by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(Unit) {
        try {
            model.hub?.worktreeSettings()?.let { location = it.location; folder = it.folder.orEmpty() }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            if ((e as? HubError)?.code == "http_404") hubTooOld = true else error = e.message
        }
    }
    if (hubTooOld) return
    fun save() {
        val at = location ?: return
        val path = folder.trim()
        if (at == "folder" && path.isEmpty()) return
        scope.launch {
            val hub = model.hub ?: return@launch
            runCatching { hub.setWorktreeSettings(WorktreeSettingsView(location = at, folder = path.takeIf { at == "folder" })) }
                .onSuccess { error = null }.onFailure { error = it.message }
        }
    }
    SectionHead("Worktrees")
    Note("Agents work in the project’s own folder. When you ask for a new worktree, it goes here.")
    listOf(
        Triple("sibling", "Next to the project", "~/work/app-fix-login, beside ~/work/app"),
        Triple("herdr", "Herdr’s folder", "~/.herdr/worktrees/app/fix-login"),
        Triple("folder", "Another folder", "app-fix-login, in a folder you type"),
    ).forEachIndexed { i, (id, title, detail) ->
        RadioRow(
            title, location == id, Modifier.testTag("worktrees-$id"), offered = location != null, first = i == 0,
            onClick = { location = id; save() },
        ) { Note(detail) }
    }
    if (location == "folder") {
        Row(Modifier.fillMaxWidth().heightIn(min = 44.dp).padding(start = 34.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.weight(1f)) {
                BasicTextField(
                    folder, { folder = it }, Modifier.fillMaxWidth().testTag("worktreeFolder"),
                    textStyle = Type.mono(14f).copy(color = palette.ink), singleLine = true, cursorBrush = SolidColor(palette.ac),
                    decorationBox = { inner ->
                        if (folder.isEmpty()) Text("~/worktrees", style = Type.mono(14f), color = palette.mut)
                        inner()
                    },
                )
            }
            Text("Save", Modifier.clickable { save() }.padding(8.dp), style = Type.meta, color = palette.ac)
        }
    }
    error?.let { Note(it, color = palette.bad) }
    Hairline()
}
