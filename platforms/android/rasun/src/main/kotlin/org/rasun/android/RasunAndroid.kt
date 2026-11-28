package org.rasun.android

import android.content.Context

/** Initializes Android's system certificate verifier before starting the Rust engine. */
object RasunAndroid {
    private var initialized = false

    @Synchronized
    fun initialize(context: Context) {
        if (initialized) return
        Class.forName(
            "org.rustls.platformverifier.CertificateVerifier",
            true,
            context.applicationContext.classLoader,
        )
        System.loadLibrary("rasun_ffi")
        initializeTls(context.applicationContext)
        initialized = true
    }

    @JvmStatic
    private external fun initializeTls(context: Context)
}
