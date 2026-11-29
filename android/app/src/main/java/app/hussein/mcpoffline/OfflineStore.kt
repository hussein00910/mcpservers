package app.hussein.mcpoffline

import android.content.res.AssetManager
import android.net.Uri
import android.webkit.WebResourceResponse
import org.json.JSONObject
import java.io.ByteArrayInputStream
import java.io.IOException

/**
 * Serves every request from the bundled copy of the site (assets/site, built by the Rust crawler)
 * and from the app's own pages (assets/app). Anything else is blocked, so the app never touches
 * the network.
 */
class OfflineStore(private val assets: AssetManager) {

    private class Entry(val file: String, val mime: String, val encoding: String?)

    private val manifest: Map<String, Entry> by lazy { loadManifest() }

    private fun loadManifest(): Map<String, Entry> = try {
        assets.open("site/manifest.json").use { s ->
            val obj = JSONObject(String(s.readBytes(), Charsets.UTF_8))
            val map = HashMap<String, Entry>(obj.length() * 2)
            val keys = obj.keys()
            while (keys.hasNext()) {
                val k = keys.next()
                val e = obj.getJSONObject(k)
                val parts = e.optString("t", "application/octet-stream").split(";")
                val mime = parts[0].trim().ifEmpty { "application/octet-stream" }
                val enc = parts.drop(1).map { it.trim() }.firstOrNull { it.startsWith("charset=", true) }
                    ?.substringAfter("=")
                    ?: if (mime.startsWith("text/")) "utf-8" else null
                map[k] = Entry(e.getString("f"), mime, enc)
            }
            map
        }
    } catch (e: IOException) {
        emptyMap()
    }

    fun serve(uri: Uri): WebResourceResponse? {
        val host = uri.host?.lowercase() ?: return blocked()
        return when {
            host == APP_HOST -> serveApp(uri)
            host == SITE_HOST || host == "www.$SITE_HOST" -> serveSite(uri)
            else -> blocked()
        }
    }

    private fun serveApp(uri: Uri): WebResourceResponse {
        val path = uri.path.orEmpty().ifEmpty { "/" }
        return when (path) {
            "/", "/index.html" -> asset("app/index.html", "text/html", "utf-8")
            "/index.json" -> asset("site/index.json", "application/json", "utf-8")
            else -> asset("app$path", guessMime(path), if (path.endsWith(".js") || path.endsWith(".css")) "utf-8" else null)
        }
    }

    private fun serveSite(uri: Uri): WebResourceResponse {
        val entry = lookup(uri)
        if (entry != null) return asset("site/${entry.file}", entry.mime, entry.encoding)
        val accept = uri.path.orEmpty().substringAfterLast('.', "")
        return if (accept in IMAGE_EXT) {
            WebResourceResponse("image/png", null, 404, "Not Found", emptyMap(), ByteArrayInputStream(ByteArray(0)))
        } else {
            WebResourceResponse(
                "text/html", "utf-8", 404, "Not Found", emptyMap(),
                ByteArrayInputStream(NOT_SAVED_HTML.toByteArray(Charsets.UTF_8)),
            )
        }
    }

    private fun lookup(uri: Uri): Entry? {
        var path = uri.encodedPath.orEmpty().ifEmpty { "/" }
        val query = uri.encodedQuery
        val keys = ArrayList<String>(4)
        keys += "https://$SITE_HOST$path" + (if (query != null) "?$query" else "")
        if (path.length > 1 && path.endsWith("/")) path = path.trimEnd('/')
        val page = uri.getQueryParameter("page")
        if (page != null && page != "1") keys += "https://$SITE_HOST$path?page=$page"
        keys += "https://$SITE_HOST$path"
        return keys.firstNotNullOfOrNull { manifest[it] }
    }

    private fun asset(path: String, mime: String, enc: String?): WebResourceResponse = try {
        WebResourceResponse(mime, enc, 200, "OK", mapOf("Cache-Control" to "no-cache"), assets.open(path))
    } catch (e: IOException) {
        WebResourceResponse("text/plain", "utf-8", 404, "Not Found", emptyMap(), ByteArrayInputStream(ByteArray(0)))
    }

    private fun blocked() =
        WebResourceResponse("text/plain", "utf-8", 403, "Blocked", emptyMap(), ByteArrayInputStream(ByteArray(0)))

    private fun guessMime(path: String) = when (path.substringAfterLast('.', "").lowercase()) {
        "html" -> "text/html"
        "js" -> "text/javascript"
        "css" -> "text/css"
        "json" -> "application/json"
        "png" -> "image/png"
        "svg" -> "image/svg+xml"
        else -> "application/octet-stream"
    }

    companion object {
        const val APP_HOST = "app.local"
        const val SITE_HOST = "mcpservers.org"
        const val START_URL = "https://app.local/index.html"
        private val IMAGE_EXT = setOf("png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "avif")

        fun isLocalHost(host: String?): Boolean {
            val h = host?.lowercase() ?: return false
            return h == APP_HOST || h == SITE_HOST || h == "www.$SITE_HOST"
        }

        private const val NOT_SAVED_HTML = """<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Not saved</title>
<style>body{font:16px system-ui,sans-serif;padding:32px;text-align:center;color:#111}a{display:inline-block;margin-top:20px;padding:10px 18px;background:#111;color:#fff;border-radius:999px;text-decoration:none}</style></head>
<body><h2>هذه الصفحة غير محفوظة في النسخة المحلية</h2><p>This page is not included in the offline copy.</p>
<a href="https://app.local/index.html">الرئيسية · Home</a></body></html>"""
    }
}
