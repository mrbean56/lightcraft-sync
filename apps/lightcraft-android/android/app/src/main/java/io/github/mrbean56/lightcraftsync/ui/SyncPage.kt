package io.github.mrbean56.lightcraftsync.ui

import io.github.mrbean56.lightcraftsync.core.SyncSettings
import io.github.mrbean56.lightcraftsync.core.SyncStatus
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * Live sync, as a page from the menu drawer: pair this library with the hub, then see the
 * connection, where this device is in the library's history, who holds the edit lease, and ask
 * for it (Request Edit). While the page is open it reads the sync thread's status once a second.
 */
@Composable
fun SyncPage(vm: AppViewModel, onBack: () -> Unit) {
    var status by remember { mutableStateOf<SyncStatus?>(null) }
    var settings by remember { mutableStateOf<SyncSettings?>(null) }
    var name by remember { mutableStateOf("") }
    var host by remember { mutableStateOf("") }
    var port by remember { mutableStateOf("7991") }
    var pin by remember { mutableStateOf("") }
    var link by remember { mutableStateOf("") }
    var publicCert by remember { mutableStateOf(false) }
    var path by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf(false) }
    var code by remember { mutableStateOf<String?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var confirmingForget by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()

    LaunchedEffect(Unit) {
        while (true) {
            status = vm.syncStatusNow()
            settings = vm.syncSettingsNow()
            if (name.isBlank()) name = settings?.name ?: ""
            delay(1000)
        }
    }

    DrawerPage("Sync", onBack) {
        val s = status
        Column(Modifier.padding(horizontal = 26.3.dp, vertical = 16.dp).widthIn(max = 474.dp).fillMaxWidth()) {
            if (s == null) {
                Text("Reading the library…", color = Lc.textDim, fontFamily = Inter, fontSize = 14.sp)
                return@Column
            }
            if (!s.paired) {
                Text("This library is not paired with a hub yet.", color = Lc.text, fontFamily = Inter, fontSize = 15.sp)
                Note("The hub on the desktop shows a 6-digit PIN; entering it pairs this device for good. A hub behind a reverse proxy or tunnel (Caddy, Traefik, Cloudflare, Tailscale) presents a public certificate instead: turn on Public certificate.")
                Spacer(Modifier.height(12.dp))
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Field("Hub", host, Modifier.weight(2f)) { host = it }
                    Field("Port", port, Modifier.weight(1f), KeyboardType.Number) { port = it }
                }
                Spacer(Modifier.height(8.dp))
                Field("6-digit PIN", pin, Modifier.fillMaxWidth(), KeyboardType.NumberPassword) { pin = it }
                Spacer(Modifier.height(8.dp))
                Row(verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                    Switch(
                        checked = publicCert,
                        onCheckedChange = { publicCert = it },
                        colors = SwitchDefaults.colors(checkedTrackColor = Lc.highlight, uncheckedTrackColor = Lc.divider),
                    )
                    Text("Public certificate (proxy or tunnel)", color = Lc.text, fontFamily = Inter, fontSize = 14.sp)
                }
                if (publicCert) {
                    Field("WebSocket path (/sync)", path, Modifier.fillMaxWidth()) { path = it }
                }
                Spacer(Modifier.height(14.dp))
                Button(
                    onClick = {
                        busy = true
                        error = null
                        code = null
                        scope.launch {
                            val p = port.toIntOrNull()
                            if (p == null || p !in 1..65535) {
                                error = "The port must be 1 to 65535"
                            } else {
                                vm.syncPairPin(host.trim(), p, pin.trim(), if (publicCert) "webpki" else "pinned", path.trim())
                                    .onSuccess { code = it }
                                    .onFailure { error = it.message ?: it.toString() }
                            }
                            busy = false
                            status = vm.syncStatusNow()
                        }
                    },
                    enabled = !busy && pin.length >= 4 && host.isNotBlank(),
                    colors = ButtonDefaults.buttonColors(containerColor = Lc.highlight, contentColor = Lc.canvas),
                ) { Text(if (busy) "Pairing…" else "Pair with PIN", fontFamily = Inter, fontSize = 15.sp) }
                code?.let {
                    Spacer(Modifier.height(12.dp))
                    Text("Verification code: $it", color = Lc.text, fontFamily = Inter, fontSize = 15.sp)
                    Note("The hub shows the same 8 hex digits: if it does not, someone is in the middle.")
                }
                Spacer(Modifier.height(20.dp))
                Field("Pairing link (lcsync://…)", link, Modifier.fillMaxWidth()) { link = it }
                Spacer(Modifier.height(8.dp))
                TextButton(
                    onClick = {
                        busy = true
                        error = null
                        code = null
                        scope.launch {
                            vm.syncPairLink(link.trim())
                                .onFailure { error = it.message ?: it.toString() }
                            busy = false
                            status = vm.syncStatusNow()
                        }
                    },
                    enabled = !busy && link.trim().startsWith("lcsync://"),
                ) { Text(if (busy) "Pairing…" else "Pair with link", color = Lc.highlight, fontFamily = Inter, fontSize = 15.sp) }
            } else {
                Row1("Hub", s.hub)
                Row1("Device", s.device)
                Row1(
                    "Editing",
                    when {
                        s.holderIsUs -> "this device"
                        s.holder.isEmpty() -> "nobody (no lease)"
                        else -> s.holder
                    },
                )
                Row1(
                    "Connection",
                    if (s.connected) "online" else s.offlineSecs?.let { "offline, as of ${it / 60u} min ago" } ?: "offline",
                )
                Row1("Applied", "${s.position} changes")
                Row1("Pending", "${s.pending} not yet on the hub")
                if (s.readOnly && !s.holderIsUs) {
                    Spacer(Modifier.height(10.dp))
                    Text(
                        "Read-only: ${if (s.holder.isEmpty()) "no device holds the edit lease" else "${s.holder} is editing"}.",
                        color = Lc.highlight,
                        fontFamily = Inter,
                        fontSize = 14.sp,
                    )
                }
                Spacer(Modifier.height(14.dp))
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(
                        onClick = { scope.launch { vm.syncRequestEdit(); status = vm.syncStatusNow() } },
                        enabled = s.connected && !s.holderIsUs,
                        colors = ButtonDefaults.buttonColors(containerColor = Lc.highlight, contentColor = Lc.canvas),
                    ) { Text("Request Edit", fontFamily = Inter, fontSize = 15.sp) }
                    if (!confirmingForget) {
                        TextButton(onClick = { confirmingForget = true }) {
                            Text("Forget pairing", color = Lc.textDim, fontFamily = Inter, fontSize = 15.sp)
                        }
                    }
                }
                if (confirmingForget) {
                    Text("Stop syncing this library? The hub keeps its copy.", color = Lc.text, fontFamily = Inter, fontSize = 14.sp)
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(
                            onClick = {
                                confirmingForget = false
                                scope.launch { vm.syncUnpair(); status = vm.syncStatusNow() }
                            },
                            colors = ButtonDefaults.buttonColors(containerColor = Lc.highlight, contentColor = Lc.canvas),
                        ) { Text("Unpair", fontFamily = Inter, fontSize = 15.sp) }
                        TextButton(onClick = { confirmingForget = false }) { Text("Cancel", color = Lc.textDim, fontFamily = Inter) }
                    }
                }
                val set = settings
                if (set != null) {
                    Spacer(Modifier.height(10.dp))
                    Row(Modifier.fillMaxWidth().padding(vertical = 2.dp)) {
                        Text("Name", color = Lc.textDim, fontFamily = Inter, fontSize = 14.sp, modifier = Modifier.widthIn(min = 110.dp))
                        OutlinedTextField(
                            value = name,
                            onValueChange = { name = it },
                            singleLine = true,
                            textStyle = androidx.compose.ui.text.TextStyle(fontFamily = Inter, fontSize = 14.sp),
                            colors = OutlinedTextFieldDefaults.colors(
                                focusedTextColor = Lc.text,
                                unfocusedTextColor = Lc.text,
                                focusedBorderColor = Lc.highlight,
                                unfocusedBorderColor = Lc.divider,
                                cursorColor = Lc.highlight,
                            ),
                            modifier = Modifier.weight(1f),
                        )
                        TextButton(onClick = { vm.syncRename(name) }) { Text("Rename", color = Lc.highlight, fontFamily = Inter, fontSize = 14.sp) }
                    }
                    SwitchRow("Sync in background", set.background, "Keeps syncing when the app is not on screen (a notification shows it).") { on ->
                        settings = set.copy(background = on)
                        vm.syncSetBackground(on)
                    }
                    SwitchRow(
                        "Wi-Fi only",
                        set.wifiOnly,
                        if (!set.wifiOnly) "Uploads and downloads use any network." else if (set.unmetered) "On Wi-Fi now; transfers wait if this network becomes metered." else "Waiting for Wi-Fi: the current network is metered.",
                    ) { on ->
                        settings = set.copy(wifiOnly = on)
                        vm.syncSetWifiOnly(on)
                    }
                    if (set.toUpload > 0u) Row1("To upload", "${set.toUpload} file(s) the hub does not have yet")
                    SwitchRow(
                        "Keep picked & starred",
                        set.pinPicked,
                        if (set.pinPicked) {
                            "Picked and starred photos' originals download here on their own, and stay outside the cache below.${if (set.unmetered) "" else " On mobile data you are asked first."}"
                        } else {
                            "Off: their originals are downloaded only when you open them."
                        },
                    ) { on ->
                        settings = set.copy(pinPicked = on)
                        vm.syncSetPinPicked(on)
                    }
                    if (set.pinned > 0u) Row1("Pinned", "${set.pinned} photo(s), ${bytesText(set.pinnedBytes)}")
                    Spacer(Modifier.height(6.dp))
                    Row(Modifier.fillMaxWidth().padding(vertical = 4.dp)) {
                        Text("Downloads", color = Lc.textDim, fontFamily = Inter, fontSize = 14.sp, modifier = Modifier.widthIn(min = 110.dp))
                        Text("${gigabytes(set.cacheUsed)} of ${gigabytes(set.cacheCap)} kept", color = Lc.text, fontFamily = Inter, fontSize = 14.sp)
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        for (gb in listOf(5uL, 10uL, 20uL, 50uL)) {
                            TextButton(onClick = { settings = set.copy(cacheCap = gb * (1uL shl 30)); vm.syncSetCacheCap(gb * (1uL shl 30)) }) {
                                Text(
                                    "${gb} GB",
                                    color = if (set.cacheCap == gb * (1uL shl 30)) Lc.highlight else Lc.textDim,
                                    fontFamily = Inter,
                                    fontSize = 14.sp,
                                )
                            }
                        }
                    }
                    TextButton(onClick = { vm.openBatterySettings() }) {
                        Text("Battery optimization for LightCraft…", color = Lc.textDim, fontFamily = Inter, fontSize = 14.sp)
                    }
                }
                Note("The grid shows small JPEGs synced from a device that has the originals; opening a photo downloads just that original, kept up to the cache size above.")
            }
            val e = error ?: s.error
            if (e != null) {
                Spacer(Modifier.height(12.dp))
                Text(e, color = Lc.highlight, fontFamily = Inter, fontSize = 14.sp)
            }
        }
    }
}

@Composable
private fun SwitchRow(label: String, checked: Boolean, note: String, onChange: (Boolean) -> Unit) {
    Row(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
        Text(label, color = Lc.textDim, fontFamily = Inter, fontSize = 14.sp, modifier = Modifier.widthIn(min = 110.dp).weight(1f))
        Switch(
            checked = checked,
            onCheckedChange = onChange,
            colors = SwitchDefaults.colors(checkedTrackColor = Lc.highlight, uncheckedTrackColor = Lc.divider),
        )
    }
    Text(note, color = Lc.textDim, fontFamily = Inter, fontSize = 12.sp, lineHeight = 16.sp)
}

/** "12 photos, 340 MB": the pinned set and the mobile-data question. */
fun bytesText(bytes: ULong): String =
    if (bytes >= (1uL shl 30)) {
        val gb = bytes.toDouble() / (1uL shl 30).toDouble()
        if (gb >= 9.95) "%.0f GB".format(gb) else "%.1f GB".format(gb)
    } else {
        "${(bytes / (1uL shl 20)).coerceAtLeast(1u)} MB"
    }

private fun gigabytes(bytes: ULong): String = if (bytes >= (1uL shl 30)) "${(bytes.toDouble() / (1uL shl 30).toDouble()).let { if (it >= 9.95) "%.0f".format(it) else "%.1f".format(it) }} GB" else "${bytes / (1uL shl 20)} MB"

@Composable
private fun Row1(label: String, value: String) {
    Row(Modifier.fillMaxWidth().padding(vertical = 5.dp)) {
        Text(label, color = Lc.textDim, fontFamily = Inter, fontSize = 14.sp, modifier = Modifier.widthIn(min = 110.dp))
        Text(value, color = Lc.text, fontFamily = Inter, fontSize = 14.sp)
    }
}

@Composable
private fun Note(text: String) {
    Spacer(Modifier.height(8.dp))
    Text(text, color = Lc.textDim, fontFamily = Inter, fontSize = 13.sp, lineHeight = 17.sp)
}

@Composable
private fun Field(label: String, value: String, modifier: Modifier, keyboard: KeyboardType = KeyboardType.Text, onChange: (String) -> Unit) {
    OutlinedTextField(
        value = value,
        onValueChange = onChange,
        label = { Text(label, fontFamily = Inter) },
        singleLine = true,
        keyboardOptions = KeyboardOptions(keyboardType = keyboard),
        colors = OutlinedTextFieldDefaults.colors(
            focusedTextColor = Lc.text,
            unfocusedTextColor = Lc.text,
            focusedBorderColor = Lc.highlight,
            unfocusedBorderColor = Lc.divider,
            focusedLabelColor = Lc.textDim,
            unfocusedLabelColor = Lc.textDim,
            cursorColor = Lc.highlight,
        ),
        modifier = modifier,
    )
}
