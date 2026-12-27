import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.compose)
    alias(libs.plugins.parcelize)
}

android {
    namespace = "io.github.crabplay"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }

    defaultConfig {
        applicationId = "io.github.crabplay"
        minSdk = 29
        targetSdk = 36
        versionName = "0.1.0"
        // 1.2.3 is 10203: Android only installs what is newer.
        versionCode = versionName!!.split(".").fold(0) { code, part -> code * 100 + part.toInt() }
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    // The key every release has to have, or it does not install over the one before.
    val releaseKey = System.getenv("ANDROID_KEYSTORE")?.let { path ->
        signingConfigs.create("release") {
            storeFile = file(path)
            storePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD")
            keyAlias = "crabplay"
            keyPassword = storePassword
        }
    }
    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            // Without that key, installs only over builds of this computer.
            signingConfig = releaseKey ?: signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    buildFeatures {
        aidl = true
        compose = true
    }
    lint {
        // A call that is newer than minSdk crashes on older phones; fail release builds too.
        fatal += "NewApi"
        warningsAsErrors = true
        // These change without us: new versions come out.
        disable += listOf("AndroidGradlePluginVersion", "GradleDependency", "NewerVersionAvailable", "OldTargetApi")
    }
    testOptions {
        unitTests.isIncludeAndroidResources = true
    }
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.JVM_17
    }
}

dependencies {
    implementation(platform(libs.compose.bom))
    implementation(libs.activity.compose)
    implementation(libs.compose.material3)
    implementation(libs.core.ktx)
    implementation(libs.core.splashscreen)
    implementation(libs.lifecycle.runtime.compose)
    implementation(libs.navigation.ui)
    implementation(libs.shizuku.api)
    implementation(libs.shizuku.provider)

    debugImplementation(libs.compose.ui.test.manifest)
    testImplementation(platform(libs.compose.bom))
    testImplementation(libs.compose.ui.test.junit4)
    testImplementation(libs.junit)
    testImplementation(libs.robolectric)
}

// The Rust core: `cargo ndk` builds libcrabplay_jni.so into src/main/jniLibs.
val workspace: File = rootDir.resolve("../..")
val cargoNdk = tasks.register<Exec>("cargoNdk") {
    workingDir = workspace
    commandLine(
        "cargo", "ndk", "-t", "arm64-v8a", "-t", "x86_64",
        "-o", "clients/android/app/src/main/jniLibs",
        "build", "--release", "-p", "crabplay-ffi",
    )
}

// What the app says about the work of others is what the repository says: each file is named after
// what it is for and its licence.
val licences = tasks.register<Sync>("licences") {
    from(workspace.resolve("NOTICE"))
    from(workspace.resolve("LICENSE")) { rename { "CrabPlay, Apache-2.0" } }
    from(workspace.resolve("crates/crabplay-core/LICENSES")) {
        rename("""(BSD-\d-Clause|[A-Z]+)-(.+)\.txt""", "$2, $1")
    }
    from(workspace.resolve("crates/crabplay-fairplay")) {
        include("LICENSE-*")
        rename("LICENSE-(.+)", "crabplay-fairplay, $1")
    }
    into(layout.buildDirectory.dir("assets/licences"))
}
android.sourceSets.named("main") { assets.directories.add("build/assets") }
tasks.named("preBuild") { dependsOn(cargoNdk, licences) }

// The tests load the core built for this computer.
val cargoHost = tasks.register<Exec>("cargoHost") {
    workingDir = workspace
    commandLine("cargo", "build", "-p", "crabplay-ffi")
}
tasks.withType<Test>().configureEach {
    dependsOn(cargoHost)
    val target = System.getenv("CARGO_TARGET_DIR") ?: "$workspace/target"
    systemProperty("java.library.path", "$target/debug")
}
