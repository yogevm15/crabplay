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
        versionCode = 1
        versionName = "0.1.0"
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            // Signed with the debug key so `assembleRelease` installs as is;
            // use your own key for distribution.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    buildFeatures {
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

    debugImplementation(libs.compose.ui.test.manifest)
    testImplementation(platform(libs.compose.bom))
    testImplementation(libs.compose.ui.test.junit4)
    testImplementation(libs.junit)
    testImplementation(libs.robolectric)
}

// The Rust core: `cargo ndk` builds libcrabplay_jni.so into src/main/jniLibs.
val workspace: File = rootDir.resolve("../..")
val cargoNdk by tasks.registering(Exec::class) {
    workingDir = workspace
    commandLine(
        "cargo", "ndk", "-t", "arm64-v8a", "-t", "x86_64",
        "-o", "clients/android/app/src/main/jniLibs",
        "build", "--release", "-p", "crabplay-ffi",
    )
}
tasks.named("preBuild") { dependsOn(cargoNdk) }

// The tests load the core built for this computer.
val cargoHost by tasks.registering(Exec::class) {
    workingDir = workspace
    commandLine("cargo", "build", "-p", "crabplay-ffi")
}
tasks.withType<Test>().configureEach {
    dependsOn(cargoHost)
    val target = System.getenv("CARGO_TARGET_DIR") ?: "$workspace/target"
    systemProperty("java.library.path", "$target/debug")
}
