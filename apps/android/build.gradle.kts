plugins {
    // AGP 9.5 requires Gradle 9.6+; the wrapper pins Gradle 9.9.4.
    id("com.android.application") version "9.5.3" apply false
    // No org.jetbrains.kotlin.android plugin: AGP 9.0+ has built-in Kotlin
    // support and rejects the KGP android plugin.
}
