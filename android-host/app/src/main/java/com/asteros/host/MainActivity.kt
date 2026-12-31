package com.asteros.host

import android.annotation.SuppressLint
import android.app.Activity
import android.graphics.Color
import android.os.Bundle
import android.util.Log
import android.view.Gravity
import android.view.View
import android.webkit.CookieManager
import android.webkit.JavascriptInterface
import android.webkit.WebChromeClient
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import org.json.JSONObject
import java.io.File
import java.net.HttpURLConnection
import java.net.ServerSocket
import java.net.URL
import java.util.concurrent.atomic.AtomicBoolean
import java.util.zip.ZipInputStream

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
 * Backend tertanam (perbaikan bug "tidak terhubung" di HP): APK membawa
 * backend Rust asli sebagai jniLibs/arm64-v8a/libasteros-backend.so
 * (diekstrak Android ke nativeLibraryDir, bisa dieksekusi dari sana)
 * plus shell + sidecar sebagai assets/runtime. Saat pertama jalan,
 * assets disalin ke filesDir/runtime, backend dijalankan dengan
 * ASTER_ROOT=filesDir/runtime, ASTER_DATA=filesDir/data, PORT bebas
 * 8787..8796, ditunggu sehat (GET /api/health app=="asteros-backend";
 * backend lama: /api/status nama=="AsterOS"), baru shell dimuat.
 * stdout/stderr backend + catatan host ke filesDir/backend.log.
 * Backend mati saat aplikasi di latar -> di-restart di onResume.
 *
 * Fallback jujur bila APK dibangun tanpa binary backend (cross-compile
 * gagal di workflow): shell tertanam dimuat dari berkas lokal dengan
 * banner "backend tidak tersedia" — fitur yang butuh backend memang
 * tidak jalan, tidak disimulasikan.
 *
 * Mode pengembangan: extra intent "aster_url" memuat URL itu langsung
 * tanpa backend tertanam (mis. http://192.168.1.10:8787/ dari laptop).
 */
class MainActivity : Activity() {

    private lateinit var root: FrameLayout
    private lateinit var shell: WebView
    private lateinit var overlay: LinearLayout
    private lateinit var overlayStatus: TextView
    private lateinit var overlayDetail: TextView
    private lateinit var retryButton: Button
    private lateinit var spinner: ProgressBar
    private val children = mutableMapOf<String, WebView>()

    private val backendLock = Any()
    private val booting = AtomicBoolean(false)
    private val watchdogJalan = AtomicBoolean(false)
    @Volatile private var bootSelesai = false
    @Volatile private var backendProcess: Process? = null
    @Volatile private var backendPort = PORT_AWAL
    @Volatile private var shellDimuatPort = -1
    @Volatile private var modeFallback = false
    @Volatile private var modeDev = false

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
            webChromeClient = WebChromeClient()
            webViewClient = object : WebViewClient() {
                override fun onReceivedError(
                    view: WebView, request: WebResourceRequest, error: WebResourceError
                ) {
                    super.onReceivedError(view, request, error)
                    if (request.isForMainFrame && !modeDev) {
                        tampilGalat(
                            "Shell AsterOS tidak bisa dimuat dari backend lokal.",
                            "Port $backendPort • log: ${logFile().absolutePath}"
                        )
                    }
                }

                override fun onPageFinished(view: WebView, url: String?) {
                    super.onPageFinished(view, url)
                    if (modeFallback && url != null && url.startsWith("file:")) {
                        suntikBannerFallback()
                    }
                }
            }
        }
        root.addView(shell)
        overlay = buatOverlay()
        root.addView(overlay)
        setContentView(root)

        val devUrl = intent?.getStringExtra("aster_url")
        if (!devUrl.isNullOrEmpty()) {
            modeDev = true
            bootSelesai = true
            overlay.visibility = View.GONE
            shell.loadUrl(devUrl)
        } else {
            mulaiBackend()
            mulaiWatchdog()
        }
    }

    /**
     * Watchdog foreground: backend mati/hung saat aplikasi terbuka ->
     * restart otomatis (tanpa overlay selama shell masih tampil; overlay
     * error hanya bila restart gagal). Cek identitas /api/health tiap
     * 5 detik, restart setelah 3x tidak sehat berturut-turut.
     */
    private fun mulaiWatchdog() {
        if (!watchdogJalan.compareAndSet(false, true)) return
        Thread {
            var tidakSehat = 0
            while (!isFinishing && !isDestroyed) {
                Thread.sleep(5000)
                if (modeDev || modeFallback || !bootSelesai || booting.get()) {
                    tidakSehat = 0
                    continue
                }
                if (backendHealthy(backendPort)) {
                    tidakSehat = 0
                    continue
                }
                tidakSehat++
                if (tidakSehat >= 3) {
                    tidakSehat = 0
                    hostLog("backend tidak sehat (watchdog), restart")
                    mulaiBackend(tampilOverlay = false)
                }
            }
            watchdogJalan.set(false)
        }.apply { isDaemon = true }.start()
    }

    private fun buatOverlay(): LinearLayout {
        val d = resources.displayMetrics.density
        fun dp(v: Int) = (v * d).toInt()
        spinner = ProgressBar(this)
        overlayStatus = TextView(this).apply {
            text = "Menyiapkan AsterOS…"
            setTextColor(Color.rgb(232, 226, 242))
            textSize = 20f
            gravity = Gravity.CENTER
        }
        overlayDetail = TextView(this).apply {
            text = "Backend lokal sedang dijalankan di HP ini."
            setTextColor(Color.rgb(201, 194, 218))
            textSize = 15f
            gravity = Gravity.CENTER
        }
        retryButton = Button(this).apply {
            text = "Coba lagi"
            minHeight = dp(48)
            visibility = View.GONE
            setOnClickListener { mulaiBackend() }
        }
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(Color.rgb(20, 18, 24))
            setPadding(dp(28), dp(28), dp(28), dp(28))
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            addView(overlayStatus)
            addView(spinner, LinearLayout.LayoutParams(dp(48), dp(48)).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                topMargin = dp(18)
                bottomMargin = dp(18)
            })
            addView(overlayDetail)
            addView(retryButton, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                topMargin = dp(18)
            })
        }
    }

    private fun tampilMemuat(detail: String) {
        runOnUiThread {
            overlay.visibility = View.VISIBLE
            spinner.visibility = View.VISIBLE
            retryButton.visibility = View.GONE
            overlayStatus.text = "Menyiapkan AsterOS…"
            overlayDetail.text = detail
        }
    }

    private fun tampilGalat(pesan: String, detail: String) {
        runOnUiThread {
            overlay.visibility = View.VISIBLE
            spinner.visibility = View.GONE
            retryButton.visibility = View.VISIBLE
            overlayStatus.text = "Backend AsterOS tidak bisa jalan"
            overlayDetail.text = "$pesan\n\n$detail"
        }
    }

    private fun logFile(): File = File(filesDir, "backend.log")

    private fun hostLog(msg: String) {
        Log.i("AsterOS", msg)
        runCatching {
            logFile().appendText("[${System.currentTimeMillis() / 1000}] host: $msg\n")
        }
    }

    /** Jalankan/pastikan backend di thread latar, lalu muat shell. */
    private fun mulaiBackend(tampilOverlay: Boolean = true) {
        if (!booting.compareAndSet(false, true)) return
        if (tampilOverlay) {
            tampilMemuat("Backend lokal sedang dijalankan di HP ini.")
        }
        Thread {
            try {
                val hasil = ensureBackend()
                bootSelesai = true
                runOnUiThread {
                    when (hasil) {
                        is Hasil.Port -> {
                            modeFallback = false
                            if (shellDimuatPort != hasil.port) {
                                shellDimuatPort = hasil.port
                                shell.loadUrl("http://127.0.0.1:${hasil.port}/")
                            }
                            overlay.visibility = View.GONE
                        }
                        is Hasil.Fallback -> {
                            modeFallback = true
                            shellDimuatPort = -1
                            shell.loadUrl("file://${hasil.shellFile.absolutePath}")
                            overlay.visibility = View.GONE
                        }
                        is Hasil.Gagal -> tampilGalat(
                            hasil.pesan,
                            "Log: ${logFile().absolutePath}"
                        )
                    }
                }
            } finally {
                booting.set(false)
            }
        }.start()
    }

    private sealed class Hasil {
        data class Port(val port: Int) : Hasil()
        data class Fallback(val shellFile: File, val alasan: String) : Hasil()
        data class Gagal(val pesan: String) : Hasil()
    }

    /**
     * Pastikan backend sehat; kembalikan port-nya. Ditunggu s.d. 30
     * detik dengan retry spawn. Hanya dipanggil dari thread latar.
     */
    private fun ensureBackend(): Hasil {
        synchronized(backendLock) {
            val proses = backendProcess
            if (proses != null && proses.isAlive && backendHealthy(backendPort)) {
                return Hasil.Port(backendPort)
            }
            if (proses != null) {
                runCatching { proses.destroy() }
                backendProcess = null
            }

            val runtime = File(filesDir, "runtime")
            val shellFile = File(runtime, "shell/index.html")
            val ekstrakError = runCatching { ekstrakAssets(runtime) }.exceptionOrNull()
            if (ekstrakError != null) {
                hostLog("gagal ekstrak assets runtime: ${ekstrakError.message}")
                return Hasil.Gagal(
                    "Gagal menyiapkan berkas AsterOS: ${ekstrakError.message}"
                )
            }

            // Payload all-in-one (linux-minimal/Tinydroid/alpine-android/
            // ArtCraft, terkompresi) diekstrak sekali saat first-run.
            // Gagal ekstrak tidak memblokir shell; dicatat jujur di log.
            runCatching { ekstrakPayload() }
                .onFailure { hostLog("gagal ekstrak payload all-in-one: ${it.message}") }

            val binary = File(applicationInfo.nativeLibraryDir, "libasteros-backend.so")
            if (!binary.exists()) {
                val alasan = "APK ini dibangun tanpa binary backend " +
                    "(cross-compile aarch64-linux-android gagal di workflow)"
                hostLog("$alasan; fallback shell tertanam tanpa backend")
                return if (shellFile.exists()) {
                    Hasil.Fallback(shellFile, alasan)
                } else {
                    Hasil.Gagal("$alasan dan shell tertanam juga tidak ada.")
                }
            }

            val deadline = System.currentTimeMillis() + 30_000
            var attempt = 0
            var lastError = "backend tidak sehat dalam 30 detik"
            while (true) {
                attempt++
                // Backend AsterOS sehat milik proses lain: pakai bersama.
                for (port in PORT_AWAL..PORT_AKHIR) {
                    if (backendHealthy(port)) {
                        hostLog("backend AsterOS sehat sudah jalan di port $port, dipakai bersama")
                        backendPort = port
                        return Hasil.Port(port)
                    }
                }
                var chosen = -1
                for (port in PORT_AWAL..PORT_AKHIR) {
                    if (portFree(port)) {
                        chosen = port
                        break
                    }
                    hostLog("port $port dipakai aplikasi lain (bukan AsterOS), lewati")
                }
                if (chosen < 0) {
                    lastError = "semua port $PORT_AWAL-$PORT_AKHIR dipakai aplikasi lain"
                    hostLog(lastError)
                    break
                }
                try {
                    val dataDir = File(filesDir, "data").apply { mkdirs() }
                    val pb = ProcessBuilder(binary.absolutePath)
                        .directory(runtime)
                        .redirectErrorStream(true)
                        .redirectOutput(ProcessBuilder.Redirect.appendTo(logFile()))
                    pb.environment().apply {
                        put("ASTER_ROOT", runtime.absolutePath)
                        put("ASTER_DATA", dataDir.absolutePath)
                        put("ASTER_HOME", filesDir.absolutePath)
                        // Backend tahu ini HP Android: Tinydroid tidak
                        // bisa jalan native, install-nya ditolak jujur.
                        put("ASTER_PLATFORM", "android")
                        put("PORT", chosen.toString())
                        put("ASTER_NODE_PORT", (18787 + (chosen - PORT_AWAL)).toString())
                        put("ASTER_PAYLOAD_DIR", File(filesDir, "payload").absolutePath)
                        put("HOME", filesDir.absolutePath)
                        put("TMPDIR", cacheDir.absolutePath)
                    }
                    hostLog("menjalankan backend ${binary.absolutePath} di port $chosen")
                    val child = pb.start()
                    backendProcess = child
                    backendPort = chosen
                    val waitUntil = minOf(deadline, System.currentTimeMillis() + 10_000)
                    var sehat = false
                    while (true) {
                        if (backendHealthy(chosen)) {
                            sehat = true
                            break
                        }
                        if (!child.isAlive) {
                            lastError = "backend keluar sebelum sehat " +
                                "(kode ${runCatching { child.exitValue() }.getOrNull()}) " +
                                "di port $chosen; lihat backend.log"
                            hostLog(lastError)
                            break
                        }
                        if (System.currentTimeMillis() >= waitUntil) {
                            lastError = "backend tidak sehat dalam 10 detik " +
                                "di port $chosen; lihat backend.log"
                            hostLog(lastError)
                            runCatching { child.destroy() }
                            break
                        }
                        Thread.sleep(250)
                    }
                    if (sehat) {
                        hostLog("backend sehat di port $chosen")
                        return Hasil.Port(chosen)
                    }
                    if (backendProcess === child) backendProcess = null
                } catch (e: Exception) {
                    lastError = "gagal menjalankan backend: ${e.message}"
                    hostLog(lastError)
                }
                if (System.currentTimeMillis() >= deadline) break
                Thread.sleep(minOf(500L * attempt, 3000L))
            }
            hostLog("backend gagal jalan: $lastError")
            return Hasil.Gagal(lastError)
        }
    }

    /** Salin assets/runtime -> filesDir/runtime bila versi APK berubah. */
    private fun ekstrakAssets(runtime: File) {
        val penanda = File(runtime, ".versi-apk")
        val versi = "$VERSION_NAME-$VERSION_CODE"
        val berkas = listOf(
            "shell/index.html",
            "backend/server.mjs",
            "backend/monitor-live.mjs"
        )
        val perlu = penanda.readTextOrNull() != versi ||
            berkas.any { !File(runtime, it).exists() }
        if (!perlu) return
        for (rel in berkas) {
            val tujuan = File(runtime, rel)
            tujuan.parentFile?.mkdirs()
            assets.open("runtime/$rel").use { input ->
                tujuan.outputStream().use { input.copyTo(it) }
            }
        }
        penanda.writeText(versi)
        hostLog("assets runtime disalin ke ${runtime.absolutePath} (versi $versi)")
    }

    /** Ekstrak assets/payload/asteros-payload.zip -> filesDir/payload sekali per versi. */
    private fun ekstrakPayload() {
        val tujuan = File(filesDir, "payload")
        val penanda = File(tujuan, ".terkstrak-$VERSION_NAME-$VERSION_CODE")
        if (penanda.exists()) return
        val ada = runCatching { assets.open("payload/asteros-payload.zip") }.getOrNull()
        if (ada == null) {
            hostLog("APK tanpa payload all-in-one (assets/payload kosong)")
            return
        }
        tujuan.mkdirs()
        ZipInputStream(ada).use { zip ->
            var entri = zip.nextEntry
            while (entri != null) {
                val rel = entri.name.removePrefix("payload/")
                if (rel.isNotEmpty() && !entri.isDirectory) {
                    val berkas = File(tujuan, rel)
                    // Tolak path traversal dari isi zip.
                    if (berkas.canonicalPath.startsWith(tujuan.canonicalPath)) {
                        berkas.parentFile?.mkdirs()
                        berkas.outputStream().use { zip.copyTo(it) }
                        hostLog("payload: $rel (${berkas.length()} byte)")
                    }
                }
                zip.closeEntry()
                entri = zip.nextEntry
            }
        }
        penanda.writeText("$VERSION_NAME-$VERSION_CODE")
        hostLog("payload all-in-one terekstrak ke ${tujuan.absolutePath}")
    }

    private fun File.readTextOrNull(): String? =
        if (exists()) runCatching { readText().trim() }.getOrNull() else null

    /** Sehat = identitas AsterOS terverifikasi, bukan sekadar port terbuka. */
    private fun backendHealthy(port: Int): Boolean {
        httpGet(port, "/api/health")?.let { body ->
            if (runCatching { JSONObject(body).optString("app") }.getOrNull()
                == "asteros-backend"
            ) return true
        }
        // Backend lama belum punya /api/health.
        httpGet(port, "/api/status")?.let { body ->
            val v = runCatching { JSONObject(body) }.getOrNull()
            if (v != null && v.optString("nama") == "AsterOS" &&
                v.optString("backend") == "terhubung"
            ) return true
        }
        return false
    }

    private fun httpGet(port: Int, path: String): String? {
        var conn: HttpURLConnection? = null
        return try {
            conn = URL("http://127.0.0.1:$port$path").openConnection()
                as HttpURLConnection
            conn.connectTimeout = 400
            conn.readTimeout = 700
            conn.requestMethod = "GET"
            if (conn.responseCode != 200) null
            else conn.inputStream.bufferedReader().use { it.readText() }
        } catch (e: Exception) {
            null
        } finally {
            conn?.disconnect()
        }
    }

    private fun portFree(port: Int): Boolean =
        runCatching { ServerSocket(port).use { true } }.getOrDefault(false)

    private fun suntikBannerFallback() {
        val js = """
            (function(){
              if (document.getElementById('aster-backend-banner')) return;
              var b = document.createElement('div');
              b.id = 'aster-backend-banner';
              b.textContent = 'Backend AsterOS tidak tersedia di APK ini ' +
                '(binary backend tidak terbawa). Shell tampil, tetapi fitur ' +
                'yang butuh backend (terminal, berkas, monitor) tidak jalan.';
              b.style.cssText = 'position:fixed;left:12px;right:12px;bottom:12px;' +
                'z-index:2147483647;background:#5b2d8e;color:#fff;padding:12px 16px;' +
                'border-radius:12px;font:14px system-ui,sans-serif;line-height:1.45;' +
                'box-shadow:0 8px 28px rgba(0,0,0,.45)';
              document.body.appendChild(b);
            })();
        """.trimIndent()
        shell.evaluateJavascript(js, null)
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
            allowFileAccess = isShell // shell fallback dari berkas lokal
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
        // Overlay loading/error tetap teratas.
        root.bringChildToFront(overlay)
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
        // Backend bisa mati saat aplikasi di latar (dibunuh sistem /
        // crash): periksa dan restart, muat ulang shell bila port berubah.
        if (!modeDev && !modeFallback && bootSelesai && !booting.get()) {
            Thread {
                // Sehat milik kita atau proses lain sama-sama cukup.
                val sehat = backendHealthy(backendPort)
                if (!sehat) {
                    hostLog("backend tidak sehat saat onResume, restart")
                    mulaiBackend()
                }
            }.start()
        }
    }

    override fun onDestroy() {
        children.values.forEach { it.stopLoading(); it.destroy() }
        children.clear()
        shell.destroy()
        if (isFinishing) {
            runCatching { backendProcess?.destroy() }
            backendProcess = null
        }
        super.onDestroy()
    }

    companion object {
        private const val PORT_AWAL = 8787
        private const val PORT_AKHIR = 8796
        // Samakan dengan versionName/versionCode di app/build.gradle.kts
        // (penanda ekstrak assets runtime).
        private const val VERSION_NAME = "0.1.2"
        private const val VERSION_CODE = 3
    }
}
