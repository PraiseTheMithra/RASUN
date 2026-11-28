plugins {
    id("com.android.library")
}

android {
    namespace = "org.rasun.android"
    compileSdk = 37
    buildToolsVersion = "36.0.0"
    defaultConfig {
        minSdk = 26
        consumerProguardFiles("consumer-rules.pro")
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    sourceSets["main"].apply {
        kotlin.srcDir("../generated/kotlin")
        jniLibs.srcDir("../generated/jniLibs")
    }
}

kotlin {
    jvmToolchain(17)
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
}

dependencies {
    api("net.java.dev.jna:jna:5.19.1@aar")
    api("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    // Match the helper ABI selected by the Rust dependency graph exactly.
    val lock = rootProject.file("../../Cargo.lock").readText()
    val verifierVersion = Regex(
        """(?m)^name = "rustls-platform-verifier-android"\r?\nversion = "([^"]+)"""
    ).find(lock)?.groupValues?.get(1)
        ?: error("Resolve Cargo.lock before building Android: missing TLS verifier helper")
    api("org.rustls:rustls-platform-verifier:$verifierVersion")
}

val checkRustArtifacts by tasks.registering {
    doLast {
        val generated = rootProject.file("generated")
        check(generated.resolve("kotlin").walkTopDown().any { it.extension == "kt" }) {
            "Generate Rust bindings first: run bash scripts/build-android.sh from the repository root."
        }
        val requiredSymbols = generated.resolve("kotlin").walkTopDown()
            .filter { it.extension == "kt" }
            .flatMap { file ->
                Regex("external\\s+fun\\s+(uniffi_rasun_ffi_[A-Za-z0-9_]+)")
                    .findAll(file.readText()).map { it.groupValues[1] }
            }.toSet()
        check(requiredSymbols.isNotEmpty()) { "No native entry points found in the generated Kotlin bindings." }
        for (abi in listOf("arm64-v8a", "x86_64")) {
            val library = generated.resolve("jniLibs/$abi/librasun_ffi.so")
            check(library.isFile) {
                "Missing native library for $abi; run bash scripts/build-android.sh."
            }
            val symbols = library.readBytes().toString(Charsets.ISO_8859_1)
            val missing = requiredSymbols.filterNot { symbols.contains(it) }
            check(missing.isEmpty()) {
                "Native library for $abi is stale (missing ${missing.take(3).joinToString()}); run bash scripts/build-android.sh before assembling or installing."
            }
        }
    }
}

tasks.named("preBuild") {
    dependsOn(checkRustArtifacts)
}
