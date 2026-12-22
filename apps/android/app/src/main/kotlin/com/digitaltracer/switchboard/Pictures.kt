package com.digitaltracer.switchboard

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.LruCache
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.rememberTransformableState
import androidx.compose.foundation.gestures.transformable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import com.digitaltracer.switchboard.api.models.ImageRef
import com.digitaltracer.switchboard.core.ConversationSource
import com.digitaltracer.switchboard.core.Hub
import com.digitaltracer.switchboard.core.HubError
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext

/**
 * Pictures from agents' conversations. They can't be masked, so they show only once turned on,
 * and they are kept in memory only.
 */
class Pictures {
    /** Null until the hub has said, and with a hub that has none to give. */
    var on by mutableStateOf<Boolean?>(null)
        private set

    private val files = object : LruCache<String, ByteArray>(40 shl 20) {
        override fun sizeOf(key: String, value: ByteArray) = value.size
    }
    private val thumbs = LruCache<String, Bitmap>(200)

    /** Three at a time, so a long conversation doesn't crowd out everything else. */
    private val slots = Semaphore(3)

    suspend fun load(hub: Hub?) {
        try {
            hub?.let { on = it.imagesOn() }
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            // An older hub, or none to reach: nothing is offered.
        }
    }

    suspend fun set(now: Boolean, hub: Hub?) {
        hub ?: return
        hub.setImagesOn(now)
        on = now
        if (!now) forget()
    }

    private fun forget() {
        files.evictAll()
        thumbs.evictAll()
    }

    fun reset() {
        forget()
        on = null
    }

    private fun key(source: ConversationSource, ref: ImageRef) = "$source#${ref.id}"

    private suspend fun file(hub: Hub, source: ConversationSource, ref: ImageRef): ByteArray {
        val key = key(source, ref)
        files[key]?.let { return it }
        try {
            return slots.withPermit { files[key] ?: hub.image(source, ref.id).also { files.put(key, it) } }
        } catch (e: HubError) {
            if (e.code == "images_off") on = false
            throw e
        }
    }

    suspend fun full(hub: Hub, source: ConversationSource, ref: ImageRef): Bitmap = decode(file(hub, source, ref), 0)

    suspend fun thumb(hub: Hub, source: ConversationSource, ref: ImageRef): Bitmap {
        val key = key(source, ref)
        return thumbs[key] ?: decode(file(hub, source, ref), THUMB_PX).also { thumbs.put(key, it) }
    }

    /** The picture, halved until it's no taller than twice [height]; whole for 0. */
    private suspend fun decode(bytes: ByteArray, height: Int): Bitmap = withContext(Dispatchers.Default) {
        val size = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, size)
        var sample = 1
        while (height > 0 && size.outHeight / (sample * 2) >= height) sample *= 2
        val options = BitmapFactory.Options().apply { inSampleSize = sample }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options) ?: error("this picture can't be shown")
    }

    private companion object {
        const val THUMB_PX = 288
    }
}

private val STRIP = 96.dp
const val PICTURES_WHY =
    "Screenshots and files your agents looked at show in Conversation. Secrets in text are hidden, but a picture comes exactly as it is. Only your paired phones get them, and they aren’t stored on the hub or this phone."

/** Thumbnails in a row; or, while pictures are off, how many there are and a way to turn them on. */
@Composable
fun PictureStrip(model: AppModel, source: ConversationSource, images: List<ImageRef>) {
    val on = model.pictures.on
    if (images.isEmpty() || on == null) return
    val scope = rememberCoroutineScope()
    var asking by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    var open by remember { mutableStateOf<Int?>(null) }
    if (on) {
        LazyRow(Modifier.height(STRIP).testTag("pictures"), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            itemsIndexed(images, key = { i, _ -> i }) { i, ref ->
                Tile(model, source, ref, "Image ${i + 1} of ${images.size}") { open = i }
            }
        }
    } else {
        Row(
            Modifier.heightIn(min = 44.dp).clickable { asking = true }.testTag("showPictures"),
            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(Icons.Outlined.Image, null, Modifier.size(16.dp), tint = palette.ac)
            Text("${images.size} ${if (images.size == 1) "image" else "images"} · Show", style = Type.meta, color = palette.ac)
        }
        error?.let { Note(it, color = palette.bad) }
    }
    if (asking) {
        ChoiceSheet(
            "Show images from agents?",
            listOf(
                Triple<String, String?, () -> Unit>("Show images", PICTURES_WHY) {
                    scope.launch { runCatching { model.pictures.set(true, model.hub) }.onFailure { error = it.message } }
                },
            ),
            destructive = false,
        ) { asking = false }
    }
    open?.let { PictureViewer(model, source, images, it) { open = null } }
}

/** One thumbnail, as wide as its shape says before it has loaded, so nothing moves when it does. */
@Composable
private fun Tile(model: AppModel, source: ConversationSource, ref: ImageRef, label: String, tap: () -> Unit) {
    var image by remember(ref.id) { mutableStateOf<Bitmap?>(null) }
    var failed by remember(ref.id) { mutableStateOf(false) }
    LaunchedEffect(ref.id) {
        val hub = model.hub ?: return@LaunchedEffect
        try {
            image = model.pictures.thumb(hub, source, ref)
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            failed = true
        }
    }
    val w = ref.width ?: 0
    val h = ref.height ?: 0
    val aspect = if (w > 0 && h > 0) (w.toFloat() / h).coerceIn(0.5f, 2f) else 1.5f
    val shape = RoundedCornerShape(10.dp)
    Box(
        Modifier.width(STRIP * aspect).height(STRIP).clip(shape).background(palette.fill).border(1.dp, palette.line, shape)
            .clickable(onClick = tap).semantics { contentDescription = label }.testTag("picture"),
        Alignment.Center,
    ) {
        val shown = image
        if (shown != null) Image(shown.asImageBitmap(), null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop)
        else Icon(if (failed) Icons.Outlined.ErrorOutline else Icons.Outlined.Image, null, tint = palette.mut)
    }
}

/** The pictures full screen: swipe between them, pinch or double-tap to zoom. */
@Composable
private fun PictureViewer(model: AppModel, source: ConversationSource, images: List<ImageRef>, at: Int, close: () -> Unit) {
    Dialog(close, DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        val pager = rememberPagerState(at) { images.size }
        var zoomed by remember { mutableStateOf(false) }
        Box(Modifier.fillMaxSize().background(Color.Black).testTag("pictureViewer")) {
            HorizontalPager(pager, Modifier.fillMaxSize(), userScrollEnabled = !zoomed) { i ->
                Page(model, source, images[i], pager.currentPage == i) { zoomed = it }
            }
            Row(Modifier.fillMaxWidth().systemBarsPadding().padding(horizontal = 16.dp), Arrangement.SpaceBetween, Alignment.CenterVertically) {
                Box(Modifier.size(44.dp).clip(CircleShape).background(Color.Black.copy(alpha = 0.5f)).clickable(onClick = close), Alignment.Center) {
                    Icon(Icons.Filled.Close, "Close", tint = Color.White)
                }
                if (images.size > 1) {
                    Text(
                        "${pager.currentPage + 1} of ${images.size}",
                        Modifier.clip(CircleShape).background(Color.Black.copy(alpha = 0.5f)).padding(horizontal = 12.dp, vertical = 6.dp).testTag("pictureCount"),
                        style = Type.meta, color = Color.White,
                    )
                }
            }
        }
    }
}

@Composable
private fun Page(model: AppModel, source: ConversationSource, ref: ImageRef, current: Boolean, zoomed: (Boolean) -> Unit) {
    var image by remember(ref.id) { mutableStateOf<Bitmap?>(null) }
    var error by remember(ref.id) { mutableStateOf<String?>(null) }
    var tries by remember(ref.id) { mutableIntStateOf(0) }
    LaunchedEffect(ref.id, tries) {
        val hub = model.hub ?: return@LaunchedEffect
        try {
            image = model.pictures.full(hub, source, ref)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            error = e.message ?: e.javaClass.simpleName
        }
    }
    var scale by remember(ref.id) { mutableFloatStateOf(1f) }
    var offset by remember(ref.id) { mutableStateOf(Offset.Zero) }
    var size by remember { mutableStateOf(IntSize.Zero) }
    fun zoom(to: Float, move: Offset) {
        scale = to.coerceIn(1f, 6f)
        val x = size.width * (scale - 1) / 2
        val y = size.height * (scale - 1) / 2
        offset = Offset((offset.x + move.x).coerceIn(-x, x), (offset.y + move.y).coerceIn(-y, y))
        zoomed(scale > 1f)
    }
    // Swiped away, it goes back to fitting.
    LaunchedEffect(current) { if (!current) { scale = 1f; offset = Offset.Zero } else zoomed(scale > 1f) }
    val gestures = rememberTransformableState { by, pan, _ -> zoom(scale * by, pan) }
    Box(
        Modifier.fillMaxSize().onSizeChanged { size = it }
            .pointerInput(ref.id) { detectTapGestures(onDoubleTap = { zoom(if (scale > 1f) 1f else 3f, Offset.Zero) }) }
            .transformable(gestures, canPan = { scale > 1f }),
        Alignment.Center,
    ) {
        val shown = image
        val why = error
        when {
            shown != null -> Image(
                shown.asImageBitmap(), "Image",
                Modifier.fillMaxSize().graphicsLayer(scaleX = scale, scaleY = scale, translationX = offset.x, translationY = offset.y).testTag("pictureFull"),
            )
            why != null -> Column(Modifier.padding(32.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                Text("Couldn't show this image: $why", style = Type.sub, color = Color.White)
                Text("Try again", Modifier.clickable { error = null; tries++ }.padding(12.dp), style = Type.field, color = Color.White)
            }
            else -> CircularProgressIndicator(color = Color.White)
        }
    }
}

/** Settings › Images: the owner's yes to showing pictures, kept on the hub for every paired phone. */
@Composable
fun PictureSettingsSection(model: AppModel) {
    val on = model.pictures.on ?: return
    val scope = rememberCoroutineScope()
    var error by remember { mutableStateOf<String?>(null) }
    SectionHead("Images")
    Row(Modifier.fillMaxWidth().heightIn(min = 50.dp), verticalAlignment = Alignment.CenterVertically) {
        Text("Show images from agents", Modifier.weight(1f), style = Type.field, color = palette.ink)
        Switch(
            on, { now -> scope.launch { runCatching { model.pictures.set(now, model.hub) }.onSuccess { error = null }.onFailure { error = it.message } } },
            Modifier.testTag("picturesToggle"),
            colors = SwitchDefaults.colors(checkedTrackColor = palette.ink, checkedThumbColor = palette.inv, uncheckedTrackColor = palette.fill),
        )
    }
    Note(PICTURES_WHY)
    error?.let { Note(it, color = palette.bad) }
}
