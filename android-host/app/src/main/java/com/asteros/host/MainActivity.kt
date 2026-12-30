package com.asteros.host

import android.annotation.SuppressLint
import android.app.Activity
import android.os.Bundle
import android.view.View
import android.webkit.CookieManager
import android.webkit.JavascriptInterface
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.FrameLayout
import org.json.JSONObject

/**
 * AsterOS host Android: shell AsterOS di WebView penuh layar, halaman web
 * dibuka sebagai WebView NATIVE top-level yang menempel di area jendela
 * Browser AsterOS (bukan iframe), jadi X-Frame-Options/CSP frame-ancestors
 * (YouTube, Google, X, ...) tidak berlaku.
 *
 * Protokol dari shell: window.AsterHostBridge.postMessage(JSON
 * {cmd:"aster_native_open|bounds|navigate|visible|back|forward|reload|close",
 *  payload:{id,url,x,y,width,height,visible}}) — koordinat CSS px,
 * dikali density di sini. Shell mendeteksi bridge ini sebagai
 * window.__ASTER_HOST__ kind "android".
 *
 * URL shell: extra intent "aster_url", default backend lokal
 * http://127.0.0.1:8787/ (mis. lewat adb reverse tcp:8787 tcp:8787,
 * atau IP LAN laptop: --es aster_url http://192.168.1.10:8787/).
 */
class MainActivity : Activity() {

    private lateinit var root: FrameLayout
    private lateinit var shell: WebView
    private val children = mutableMapOf<String, WebView>()

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        root = FrameLayout(this)
        shell = WebView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            configure(this, isShell = true)
            addJavascriptInterface(Bridge(), "AsterHostBridge")
            webViewClient = WebViewClient()
            webChromeClient = WebChromeClient()
        }
        root.addView(shell)
        setContentView(root)
        val url = intent?.getStringExtra("aster_url") ?: "http://127.0.0.1:8787/"
        shell.loadUrl(url)
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun configure(wv: WebView, isShell: Boolean) {
        wv.settings.apply {
            javaScriptEnabled = true
            domStorageEnabled = true
            databaseEnabled = true
            mediaPlaybackRequiresUserGesture = false
            mixedContentMode = WebSettings.MIXED_CONTENT_ALWAYS_ALLOW
            loadWithOverviewMode = true
            useWideViewPort = true
            builtInZoomControls = !isShell
            displayZoomControls = false
            // Shell harus 1 CSS px = 1/density; jangan biarkan font scaling OS menggeser geometri.
            textZoom = 100
        }
        CookieManager.getInstance().apply {
            setAcceptCookie(true)
            setAcceptThirdPartyCookies(wv, true) // YouTube/Google butuh cookie pihak ketiga
        }
        wv.setBackgroundColor(0xFF141218.toInt())
    }

    private fun child(id: String): WebView {
        children[id]?.let { return it }
        val wv = WebView(this)
        configure(wv, isShell = false)
        wv.webChromeClient = WebChromeClient()
        wv.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(
                view: WebView, request: WebResourceRequest
            ): Boolean {
                val scheme = request.url.scheme
                return scheme != "http" && scheme != "https" // skema lain ditolak diam-diam
            }

            override fun doUpdateVisitedHistory(view: WebView, url: String?, isReload: Boolean) {
                super.doUpdateVisitedHistory(view, url, isReload)
                if (url != null) {
                    val ev = JSONObject()
                        .put("type", "url").put("id", id).put("url", url)
                    shell.evaluateJavascript(
                        "window.__asterNativeEvent && window.__asterNativeEvent($ev)", null
                    )
                }
            }
        }
        wv.layoutParams = FrameLayout.LayoutParams(40, 40)
        wv.visibility = View.GONE
        root.addView(wv) // di atas shell: lapisan native selalu teratas,
        // shell menyembunyikannya saat jendela lain menutupi area Browser.
        children[id] = wv
        return wv
    }

    private fun applyBounds(id: String, p: JSONObject) {
        val wv = children[id] ?: return
        val d = resources.displayMetrics.density
        val lp = wv.layoutParams as FrameLayout.LayoutParams
        if (p.has("x")) lp.leftMargin = (p.optDouble("x") * d).toInt()
        if (p.has("y")) lp.topMargin = (p.optDouble("y") * d).toInt()
        if (p.has("width")) lp.width = maxOf(40, (p.optDouble("width") * d).toInt())
        if (p.has("height")) lp.height = maxOf(40, (p.optDouble("height") * d).toInt())
        wv.layoutParams = lp
        if (p.has("visible")) {
            wv.visibility = if (p.optBoolean("visible")) View.VISIBLE else View.GONE
        }
    }

    private fun handle(cmd: String, p: JSONObject) {
        val id = p.optString("id", "browser").ifEmpty { "browser" }
        when (cmd) {
            "aster_native_open" -> {
                val wv = child(id)
                applyBounds(id, p)
                val url = p.optString("url")
                if (url.startsWith("http://") || url.startsWith("https://")) wv.loadUrl(url)
                if (!p.has("visible")) wv.visibility = View.VISIBLE
            }
            "aster_native_bounds", "aster_native_visible" -> applyBounds(id, p)
            "aster_native_navigate" -> {
                val url = p.optString("url")
                if (url.startsWith("http://") || url.startsWith("https://")) {
                    child(id).loadUrl(url)
                }
            }
            "aster_native_back" -> children[id]?.let { if (it.canGoBack()) it.goBack() }
            "aster_native_forward" -> children[id]?.let { if (it.canGoForward()) it.goForward() }
            "aster_native_reload" -> children[id]?.reload()
            "aster_native_close" -> children.remove(id)?.let {
                root.removeView(it); it.stopLoading(); it.destroy()
            }
        }
    }

    inner class Bridge {
        @JavascriptInterface
        fun postMessage(json: String) {
            val obj = runCatching { JSONObject(json) }.getOrNull() ?: return
            val cmd = obj.optString("cmd")
            val payload = obj.optJSONObject("payload") ?: JSONObject()
            runOnUiThread { handle(cmd, payload) }
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        val visible = children.values.firstOrNull { it.visibility == View.VISIBLE }
        when {
            visible != null && visible.canGoBack() -> visible.goBack()
            shell.canGoBack() -> shell.goBack()
            else -> super.onBackPressed()
        }
    }

    override fun onPause() {
        super.onPause()
        children.values.forEach { it.onPause() }
        shell.onPause()
    }

    override fun onResume() {
        super.onResume()
        shell.onResume()
        children.values.forEach { it.onResume() }
    }

    override fun onDestroy() {
        children.values.forEach { it.stopLoading(); it.destroy() }
        children.clear()
        shell.destroy()
        super.onDestroy()
    }
}
