plugins {
    id("com.android.application")
    // Kotlin support is built into AGP 9+; do not apply org.jetbrains.kotlin.android.
}

android {
    namespace = "io.afflux.android"
    compileSdk = 35

    defaultConfig {
        applicationId = "io.afflux.android"
        // 28: UniFFI-generated bindings call java.lang.ref.Reference.reachabilityFence (API 28+).
        minSdk = 28
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    // Kotlin jvmTarget follows compileOptions (17) via AGP 9 built-in Kotlin.

    packaging {
        jniLibs {
            useLegacyPackaging = false
        }
    }
}

dependencies {
    // Must match AGP 9.5's built-in Kotlin compiler (2.2.x): a newer stdlib
    // (2.4.x metadata) cannot be read by the built-in compiler.
    implementation("org.jetbrains.kotlin:kotlin-stdlib:2.2.20")
    // UniFFI 0.33 Kotlin bindings are JNA-based.
    implementation("net.java.dev.jna:jna:5.19.1@aar")
    // Version must match `rustls-platform-verifier-android` in the root
    // Cargo.lock (see settings.gradle.kts). Bump both together.
    implementation("org.rustls:rustls-platform-verifier:0.2.0")
}
