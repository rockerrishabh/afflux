# Afflux release R8 keeps.
# JNA (UniFFI runtime + jnidispatch native loading) reflects over these.
-keep class com.sun.jna.** { *; }
-dontwarn com.sun.jna.**
-keep class com.yausername.** { *; }
-dontwarn com.yausername.**
# UniFFI-generated Kotlin bindings (afflux_android_ffi) are reached via JNA.
-keep class uniffi.** { *; }
# Kotlin reflection/metadata used by coroutines + serialization in deps.
-keepattributes Signature, InnerClasses, EnclosingMethod
-keep class kotlin.Metadata { *; }
-dontwarn kotlin.**
# Keep native method entry points (JNI/Rust via JNA already covered above).
-keepclasseswithmembernames class * {
    native <methods>;
}
