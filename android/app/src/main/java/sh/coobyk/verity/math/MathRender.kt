package sh.coobyk.verity.math

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.LruCache

/** Small bitmap cache around the native Typst/LaTeX renderer. */
object MathRender {
    private val cache = object : LruCache<String, Bitmap>(64) {
        override fun sizeOf(key: String, value: Bitmap): Int = 1
    }

    fun bitmap(tex: String, display: Boolean, density: Float): Bitmap? {
        val key = "${if (display) "d" else "i"}:$density:$tex"
        cache.get(key)?.let { return it }
        return runCatching {
            TypstBridge.render(tex, display, density)
                ?.let { BitmapFactory.decodeByteArray(it, 0, it.size) }
        }.getOrNull()?.also { cache.put(key, it) }
    }
}
