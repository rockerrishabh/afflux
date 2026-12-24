package io.afflux.android

import android.content.Context

/**
 * JNI entry into the Rust bridge: registers Android's platform certificate
 * verifier with rustls (`rustls_platform_verifier::android::init_with_env`).
 * Must run before any HTTPS download is attempted.
 */
object AffluxTls {
    external fun nativeInit(context: Context)
}
