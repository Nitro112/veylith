plugins {
    id("com.android.application")
}

android {
    namespace = "dev.veylith.tv"
    compileSdk {
        version = release(36) { minorApiLevel = 1 }
    }

    defaultConfig {
        applicationId = "dev.veylith.tv"
        minSdk = 28
        targetSdk = 36
        versionCode = 22
        versionName = "0.3.8"
    }

    // Release signing: the Veylith release key when VEYLITH_KEYSTORE (path), VEYLITH_KEYSTORE_PASSWORD and
    // VEYLITH_KEY_ALIAS are set (GitHub release workflow, or a local release build); otherwise the local debug key.
    // An app signed with one key does not update over the other (uninstall once when switching).
    val releaseKeystore = System.getenv("VEYLITH_KEYSTORE")?.let { file(it) }?.takeIf { it.isFile }
    signingConfigs {
        if (releaseKeystore != null) {
            create("veylithRelease") {
                storeFile = releaseKeystore
                storePassword = System.getenv("VEYLITH_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("VEYLITH_KEY_ALIAS") ?: "veylith"
                keyPassword = System.getenv("VEYLITH_KEY_PASSWORD") ?: System.getenv("VEYLITH_KEYSTORE_PASSWORD")
            }
        }
    }
    buildTypes {
        release {
            isMinifyEnabled = false
            // Sideloaded dev releases are signed with the local debug key so they
            // install over debug builds (same signature, pairing data kept).
            // Release = not debuggable: no CheckJNI, full AOT/JIT (≈3× faster
            // per-packet path on the MT5887, measured).
            signingConfig = signingConfigs.getByName(if (releaseKeystore != null) "veylithRelease" else "debug")
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    testImplementation("junit:junit:4.13.2")
}
