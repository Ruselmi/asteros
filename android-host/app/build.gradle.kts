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
        versionCode = 4
        versionName = "0.1.3"
    }
    buildTypes {
        release { isMinifyEnabled = false }
    }
    androidResources {
        // Payload all-in-one sudah terkompresi (tar.gz/tar.zst di dalam
        // zip store); jangan kompres ulang di APK.
        noCompress += "zip"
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
