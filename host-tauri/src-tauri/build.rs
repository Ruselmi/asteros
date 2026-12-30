use std::path::PathBuf;

fn main() {
    // Backend Rust tertanam (satu file EXE): workflow Windows menyetel
    // ASTER_BACKEND_EXE ke asteros-backend.exe hasil build. Tanpa env itu
    // (pengembangan lokal) berkas kosong ditanam dan host memakai backend
    // yang dijalankan manual di 127.0.0.1:8787.
    println!("cargo:rerun-if-env-changed=ASTER_BACKEND_EXE");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap())
        .join("backend-embedded.bin");
    match std::env::var("ASTER_BACKEND_EXE") {
        Ok(src) if !src.is_empty() => {
            std::fs::copy(&src, &out)
                .unwrap_or_else(|e| panic!("salin backend tertanam {src}: {e}"));
        }
        _ => {
            std::fs::write(&out, b"").expect("tulis backend-embedded.bin kosong");
        }
    }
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
        "aster_restart_backend",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("gagal build tauri");
}
