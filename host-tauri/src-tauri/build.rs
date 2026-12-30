fn main() {
    // Daftarkan command custom supaya bisa diberi permission di capabilities.
    let manifest = tauri_build::AppManifest::new().commands(&[
        "aster_native_open",
        "aster_native_bounds",
        "aster_native_navigate",
        "aster_native_visible",
        "aster_native_back",
        "aster_native_forward",
        "aster_native_reload",
        "aster_native_close",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("gagal build tauri");
}
