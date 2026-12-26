plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "io.github.crabplay"
    compileSdk = 36

    defaultConfig {
        applicationId = "io.github.crabplay"
        minSdk = 29
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // Signed with the debug key so `assembleRelease` installs as is;
            // use your own key for distribution.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    lint {
        // A call that is newer than minSdk crashes on older phones; fail release builds too.
        fatal += "NewApi"
    }
    packaging {
        jniLibs.useLegacyPackaging = false
    }
}

// The Rust core: `cargo ndk` builds libcrabplay_jni.so into src/main/jniLibs.
val cargoNdk by tasks.registering(Exec::class) {
    workingDir = rootDir.resolve("../..")
    commandLine(
        "cargo", "ndk", "-t", "arm64-v8a", "-t", "x86_64",
        "-o", "clients/android/app/src/main/jniLibs",
        "build", "--release", "-p", "crabplay-ffi",
    )
}
tasks.named("preBuild") { dependsOn(cargoNdk) }

kotlin {
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
}
