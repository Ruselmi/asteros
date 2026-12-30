plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.asteros.host"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.asteros.host"
        minSdk = 26
        targetSdk = 35
        versionCode = 2
        versionName = "0.1.1"
    }
    buildTypes {
        release { isMinifyEnabled = false }
    }
    packaging {
        jniLibs {
            // Backend Rust (libasteros-backend.so) harus diekstrak ke
            // nativeLibraryDir supaya bisa dieksekusi sebagai proses;
            // .so terkompres di dalam APK tidak bisa dijalankan.
            useLegacyPackaging = true
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
}

// Sengaja tanpa dependensi: WebView bawaan Android saja.
dependencies {}
