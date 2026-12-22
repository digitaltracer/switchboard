package com.digitaltracer.switchboard

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color as AndroidColor
import android.graphics.ImageDecoder
import android.net.Uri
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.Icon
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import java.io.ByteArrayOutputStream
import kotlin.math.max
import kotlin.math.roundToInt
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * A picture about to be sent: made smaller, and as a new JPEG, so where and when it was taken
 * stay on the phone.
 */
class OutgoingPicture(val data: ByteArray, val thumb: Bitmap) {
    companion object {
        const val MOST = 4

        /** The hub takes up to 700 KB. */
        private const val MAX_BYTES = 690 * 1024
        private const val THUMB = 216

        /** Null when it can't be read as a picture. */
        suspend fun prepare(context: Context, uri: Uri): OutgoingPicture? = withContext(Dispatchers.Default) {
            var side = 2000
            while (side >= 500) {
                val image = runCatching {
                    ImageDecoder.decodeBitmap(ImageDecoder.createSource(context.contentResolver, uri)) { decoder, info, _ ->
                        decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                        val longest = max(info.size.width, info.size.height)
                        if (longest > side) {
                            val scale = side.toFloat() / longest
                            decoder.setTargetSize(
                                (info.size.width * scale).roundToInt().coerceAtLeast(1), (info.size.height * scale).roundToInt().coerceAtLeast(1),
                            )
                        }
                    }
                }.getOrNull() ?: return@withContext null
                // JPEG has no transparency; it would come out black.
                val flat = Bitmap.createBitmap(image.width, image.height, Bitmap.Config.ARGB_8888)
                Canvas(flat).apply { drawColor(AndroidColor.WHITE); drawBitmap(image, 0f, 0f, null) }
                for (quality in listOf(85, 70, 50)) {
                    val out = ByteArrayOutputStream()
                    flat.compress(Bitmap.CompressFormat.JPEG, quality, out)
                    if (out.size() <= MAX_BYTES) {
                        val w = (THUMB * flat.width / flat.height).coerceAtLeast(1)
                        return@withContext OutgoingPicture(out.toByteArray(), Bitmap.createScaledBitmap(flat, w, THUMB, true))
                    }
                }
                side = side * 3 / 4
            }
            null
        }
    }
}

/** The pictures going with a message, each with a way to take it off again. */
@Composable
fun OutgoingRow(voice: Voice, modifier: Modifier = Modifier) {
    Row(modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        voice.pictures.forEachIndexed { i, p ->
            val shape = RoundedCornerShape(10.dp)
            val aspect = (p.thumb.width.toFloat() / p.thumb.height).coerceIn(0.5f, 2f)
            Box(Modifier.width(72.dp * aspect).height(72.dp).clip(shape).border(1.dp, palette.line, shape).testTag("outgoing-$i")) {
                Image(p.thumb.asImageBitmap(), "Image ${i + 1}", Modifier.matchParentSize(), contentScale = ContentScale.Crop)
                Box(
                    Modifier.align(Alignment.TopEnd).size(40.dp).clickable { voice.pictures -= p }
                        .semantics { contentDescription = "Remove image ${i + 1}" }.padding(4.dp),
                    Alignment.TopEnd,
                ) {
                    Icon(Icons.Filled.Close, null, Modifier.size(20.dp).clip(CircleShape).background(Color.Black.copy(alpha = 0.65f)).padding(3.dp), tint = Color.White)
                }
            }
        }
    }
}
