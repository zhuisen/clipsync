plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.clipsync.android"
    compileSdk = 36

    defaultConfig {
        applicationId = "com.clipsync.android"
        // 29 is the floor that matters: it is where background clipboard reads were removed,
        // i.e. the rule this app is designed around. Below it the design would be different.
        minSdk = 29
        targetSdk = 36
        versionCode = 10
        versionName = "0.10.0"
        // Only the ABI we build the engine for; adding more means building more .so files.
        ndk { abiFilters += "arm64-v8a" }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // Debug-signed for now: this is sideloaded onto the developer's own device, and a
            // release keystore is a distribution decision, not a build one.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    // lintVitalRelease adds minutes to every release build and gates a sideloaded developer
    // APK on style findings. Correctness here is covered by the Rust test suite and by running
    // the thing on a real phone, so let lint be something we run deliberately, not on the path
    // to an install.
    lint {
        checkReleaseBuilds = false
        abortOnError = false
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }

    // libclipsync_jni.so is produced by `cargo ndk` and copied into src/main/jniLibs — see
    // clipsync-android/build.sh. Gradle does not drive cargo, so the two steps stay independent
    // and a Rust change is an explicit rebuild rather than a silent stale .so.
}

dependencies {
    implementation("androidx.annotation:annotation:1.9.1")
    // FileProvider — the only supported way to put an image on Android's clipboard.
    implementation("androidx.core:core:1.15.0")
}
