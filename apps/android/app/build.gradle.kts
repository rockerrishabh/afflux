import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

val keystorePropsText =
    providers.fileContents(rootProject.layout.projectDirectory.file("keystore.properties")).asText.orNull

val keystoreProps = Properties().apply {
    if (!keystorePropsText.isNullOrEmpty()) {
        load(keystorePropsText.reader())
    }
}

fun signingProp(envName: String, propName: String): String? =
    providers.environmentVariable(envName).orNull?.takeIf { it.isNotBlank() }
        ?: keystoreProps.getProperty(propName)?.takeIf { it.isNotBlank() }

val releaseStorePath = signingProp("AFFLUX_KEYSTORE_PATH", "storeFile")
val releaseStorePassword = signingProp("AFFLUX_KEYSTORE_PASSWORD", "storePassword")
val releaseKeyAlias = signingProp("AFFLUX_KEYSTORE_ALIAS", "keyAlias")
val releaseKeyPassword = signingProp("AFFLUX_KEY_PASSWORD", "keyPassword")
val hasReleaseSigning =
    releaseStorePath != null &&
        releaseStorePassword != null &&
        releaseKeyAlias != null &&
        releaseKeyPassword != null

android {
    namespace = "dev.afflux.app"
    compileSdk {
        version = release(37) {
            minorApiLevel = 1
        }
    }
    providers.environmentVariable("ANDROID_NDK_HOME")
        .orNull
        ?.takeIf { it.isNotBlank() }
        ?.let { ndkDir ->
            val propsFile = File(ndkDir, "source.properties")
            val propsText = providers.fileContents(layout.file(provider { propsFile })).asText.orNull
            if (!propsText.isNullOrEmpty()) {
                val props = Properties().apply { load(propsText.reader()) }
                props.getProperty("Pkg.Revision")?.trim()?.takeIf { it.isNotEmpty() }?.let {
                    ndkVersion = it
                }
            }
        }

    defaultConfig {
        applicationId = "dev.afflux.app"
        minSdk = 28
        targetSdk = 37
        versionCode = 102
        versionName = "0.1.2"
    }

    signingConfigs {
        if (hasReleaseSigning) {
            create("release") {
                storeFile = rootProject.file(releaseStorePath!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        getByName("release") {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            if (hasReleaseSigning) {
                signingConfig = signingConfigs.getByName("release")
            }
        }
    }

    val configuredAbis =
        providers.gradleProperty("affluxAbis")
            .orNull
            ?.split(',')
            ?.map { it.trim() }
            ?.filter { it.isNotEmpty() }
            ?.takeIf { it.isNotEmpty() }
            ?: listOf("arm64-v8a", "x86_64")

    splits {
        abi {
            isEnable = true
            reset()
            include(*configuredAbis.toTypedArray())
            isUniversalApk = false
        }
    }

    packaging {
        jniLibs {
            useLegacyPackaging = true
            keepDebugSymbols += setOf(
                "**/libffmpeg.zip.so",
                "**/libpython.zip.so",
                "**/libjnidispatch.so",
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2026.12.00")
    implementation(composeBom)
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.core:core-ktx:1.19.1")
    implementation("androidx.datastore:datastore-preferences:1.1.7")

    // UniFFI JNA runtime
    implementation("net.java.dev.jna:jna:5.19.1@aar")

    // Phase 0 Gate 8 / P1-04 qualified version with QuickJS (`libqjs.so`)
    val youtubedlAndroid = "0.18.1"
    implementation("io.github.junkfood02.youtubedl-android:library:$youtubedlAndroid")
    implementation("io.github.junkfood02.youtubedl-android:ffmpeg:$youtubedlAndroid")

    testImplementation("junit:junit:4.13.2")
}
