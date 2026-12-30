// AsterOS host Tauri 2 — satu window, dua lapis webview native:
//   "shell"   : shell AsterOS dari backend lokal (http://127.0.0.1:8787),
//               memenuhi window (auto_resize).
//   "browser" : halaman web top-level (BUKAN iframe) yang menempel di area
//               jendela Browser AsterOS. Karena top-level, X-Frame-Options /
//               CSP frame-ancestors (YouTube, Google, X, ...) tidak berlaku.
// Protokol dari shell: window.__ASTER_HOST__.invoke(cmd, payload),
// cmd aster_native_* dengan payload {id,url,x,y,width,height,visible}
// dalam CSS px (= logical px Tauri, shell memenuhi window).
// Windows=WebView2, Linux=WebKitGTK, macOS=WKWebView — mesin OS, tanpa
// membawa engine sendiri.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Deserialize;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, WebviewUrl};

const SHELL_URL: &str = "http://127.0.0.1:8787/";

// Disuntikkan ke webview shell sebelum halaman jalan. invoke diambil malas
// (lazy) karena __TAURI_INTERNALS__ mungkin belum ada saat script ini jalan.
const HOST_INIT: &str = r#"
window.__ASTER_HOST__ = {
  kind: "tauri",
  version: 1,
  invoke: function (cmd, payload) {
    var inv = (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke)
      || (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke);
    if (!inv) return Promise.reject(new Error("IPC Tauri tidak tersedia"));
    return inv(cmd, { payload: payload });
  }
};
"#;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Payload {
    id: Option<String>,
    url: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
    visible: Option<bool>,
}

fn label(p: &Payload) -> String {
    // Label webview hanya dari shell kita; sanitasi tetap dilakukan.
    let raw = p.id.clone().unwrap_or_else(|| "browser".into());
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean.is_empty() || clean == "shell" || clean == "main" {
        "browser".into()
    } else {
        clean
    }
}

fn parse_url(s: &str) -> Result<url::Url, String> {
    let u: url::Url = s.parse().map_err(|e| format!("URL tidak valid: {e}"))?;
    match u.scheme() {
        "http" | "https" => Ok(u),
        other => Err(format!("Skema {other} ditolak, hanya http/https")),
    }
}

fn apply_bounds(app: &AppHandle, p: &Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(p))
        .ok_or("webview native belum dibuka")?;
    if let (Some(x), Some(y)) = (p.x, p.y) {
        wv.set_position(LogicalPosition::new(x, y))
            .map_err(|e| e.to_string())?;
    }
    if let (Some(w), Some(h)) = (p.width, p.height) {
        wv.set_size(LogicalSize::new(w.max(40.0), h.max(40.0)))
            .map_err(|e| e.to_string())?;
    }
    match p.visible {
        Some(true) => wv.show().map_err(|e| e.to_string())?,
        Some(false) => wv.hide().map_err(|e| e.to_string())?,
        None => {}
    }
    Ok(())
}

// Semua command async: membuat webview dari command sinkron bisa deadlock
// di Windows (WebView2), sesuai peringatan dokumentasi Tauri.
#[tauri::command]
async fn aster_native_open(app: AppHandle, payload: Payload) -> Result<(), String> {
    let lbl = label(&payload);
    let url = parse_url(payload.url.as_deref().unwrap_or("about:blank"))?;
    if app.get_webview(&lbl).is_some() {
        let wv = app.get_webview(&lbl).unwrap();
        wv.navigate(url).map_err(|e| e.to_string())?;
        return apply_bounds(&app, &payload);
    }
    let window = app
        .get_window("main")
        .ok_or("window utama tidak ditemukan")?;
    let app2 = app.clone();
    let lbl2 = lbl.clone();
    let builder = tauri::webview::WebviewBuilder::new(&lbl, WebviewUrl::External(url))
        .on_navigation(move |u| {
            // Kabari shell supaya bilah alamat mengikuti navigasi di dalam halaman.
            if let Some(shell) = app2.get_webview("shell") {
                let ev = serde_json::json!({"type":"url","id":lbl2,"url":u.to_string()});
                let _ = shell.eval(&format!(
                    "window.__asterNativeEvent && window.__asterNativeEvent({ev})"
                ));
            }
            true
        });
    window
        .add_child(
            builder,
            LogicalPosition::new(payload.x.unwrap_or(0.0), payload.y.unwrap_or(0.0)),
            LogicalSize::new(
                payload.width.unwrap_or(800.0).max(40.0),
                payload.height.unwrap_or(600.0).max(40.0),
            ),
        )
        .map_err(|e| e.to_string())?;
    apply_bounds(&app, &payload)
}

#[tauri::command]
async fn aster_native_bounds(app: AppHandle, payload: Payload) -> Result<(), String> {
    apply_bounds(&app, &payload)
}

#[tauri::command]
async fn aster_native_visible(app: AppHandle, payload: Payload) -> Result<(), String> {
    apply_bounds(&app, &payload)
}

#[tauri::command]
async fn aster_native_navigate(app: AppHandle, payload: Payload) -> Result<(), String> {
    let url = parse_url(payload.url.as_deref().unwrap_or("about:blank"))?;
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.navigate(url).map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_back(app: AppHandle, payload: Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.eval("history.back()").map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_forward(app: AppHandle, payload: Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.eval("history.forward()").map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_reload(app: AppHandle, payload: Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.eval("location.reload()").map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_close(app: AppHandle, payload: Payload) -> Result<(), String> {
    if let Some(wv) = app.get_webview(&label(&payload)) {
        wv.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn main() {
    let shell_url: url::Url = std::env::var("ASTER_SHELL_URL")
        .unwrap_or_else(|_| SHELL_URL.into())
        .parse()
        .expect("ASTER_SHELL_URL tidak valid");
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            aster_native_open,
            aster_native_bounds,
            aster_native_navigate,
            aster_native_visible,
            aster_native_back,
            aster_native_forward,
            aster_native_reload,
            aster_native_close
        ])
        .setup(move |app| {
            let window = tauri::window::WindowBuilder::new(app, "main")
                .title("AsterOS")
                .inner_size(1280.0, 800.0)
                .build()?;
            let size = window.inner_size()?;
            let scale = window.scale_factor()?;
            window.add_child(
                tauri::webview::WebviewBuilder::new(
                    "shell",
                    WebviewUrl::External(shell_url.clone()),
                )
                .initialization_script(HOST_INIT)
                .auto_resize(),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(
                    size.width as f64 / scale,
                    size.height as f64 / scale,
                ),
            )?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("gagal menjalankan AsterOS host");
}
