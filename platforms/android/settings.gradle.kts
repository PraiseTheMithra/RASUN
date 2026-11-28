pluginManagement {
    resolutionStrategy {
        eachPlugin {
            // Use the implementation coordinates verified by the toolchain probe.
            // A mirror need not publish a separate plugin-marker artifact.
            if (requested.version != null && requested.id.id in setOf("com.android.library", "com.android.application")) {
                useModule("com.android.tools.build:gradle:${requested.version}")
            }
        }
    }
    repositories {
        val googleMavenUrl = providers.gradleProperty("rasunGoogleMavenUrl")
            .orElse(providers.environmentVariable("RASUN_GOOGLE_MAVEN_URL"))
            .orNull?.trim()?.takeIf { it.isNotEmpty() }
        if (googleMavenUrl != null) {
            maven {
                name = "ConfiguredGoogleMaven"
                url = uri(googleMavenUrl)
            }
        } else {
            google()
        }
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        // Android's platform TLS verifier has a JVM support component. Restrict
        // this upstream repository to its own group to avoid dependency shadowing.
        exclusiveContent {
            forRepository {
                maven {
                    name = "RustlsPlatformVerifier"
                    url = uri("https://raw.githubusercontent.com/rustls/rustls-platform-verifier/maven-archive/android-release-support/maven/")
                }
            }
            filter { includeGroup("org.rustls") }
        }
        val googleMavenUrl = providers.gradleProperty("rasunGoogleMavenUrl")
            .orElse(providers.environmentVariable("RASUN_GOOGLE_MAVEN_URL"))
            .orNull?.trim()?.takeIf { it.isNotEmpty() }
        if (googleMavenUrl != null) {
            maven {
                name = "ConfiguredGoogleMaven"
                url = uri(googleMavenUrl)
            }
        } else {
            google()
        }
        mavenCentral()
    }
}

rootProject.name = "rasun-android"
include(":rasun", ":demo")
