import groovy.json.JsonSlurper
import java.io.ByteArrayOutputStream
import javax.inject.Inject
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

/**
 * Collects what the app says about the work of others: the licences in the repository, and those of
 * the crates that are linked into the app, as cargo has downloaded them. Each file is named after
 * what it is for and its licence.
 */
abstract class Licences @Inject constructor(private val exec: ExecOperations) : DefaultTask() {
    @get:Internal abstract val repository: DirectoryProperty
    @get:InputFiles abstract val sources: ConfigurableFileCollection
    @get:OutputDirectory abstract val output: DirectoryProperty

    private fun cargo(vararg arguments: String): String {
        val answer = ByteArrayOutputStream()
        exec.exec {
            workingDir(repository)
            commandLine("cargo", *arguments)
            standardOutput = answer
        }
        return answer.toString()
    }

    private fun read(path: String) = repository.file(path).get().asFile.readText()

    private fun write(name: String, vararg texts: String) =
        output.file(name).get().asFile.writeText(texts.joinToString("\n\n\n") { it.trim('\n') })

    @TaskAction
    fun collect() {
        output.get().asFile.run { deleteRecursively(); mkdirs() }
        write("CrabPlay, Apache-2.0", read("LICENSE"))
        val fairplay = "crates/crabplay-fairplay/LICENSE"
        write("crabplay-fairplay, LGPL-3.0 (with GPL-3.0)", read("$fairplay-LGPL-3.0"), read("$fairplay-GPL-3.0"))
        write("NOTICE", read("NOTICE").split("\n\n").filterNot { it.startsWith("The Windows release") }.joinToString("\n\n"))
        crates()
        // These say more than the crates' own.
        for (file in repository.dir("crates/crabplay-core/LICENSES").get().asFile.listFiles()!!) {
            write(file.name.replace(Regex("""(BSD-\d-Clause|[A-Z]+)-(.+)\.txt"""), "$2, $1"), file.readText())
        }
    }

    private fun crates() {
        // Only `tree` knows what is linked, and only `metadata` where it is.
        val targets = listOf("aarch64-linux-android", "x86_64-linux-android").flatMap { listOf("--target", it) }
        val linked = cargo(
            "tree", "--package", "crabplay-ffi", *targets.toTypedArray(),
            "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}",
        ).lines().map { it.split(" v", " ").take(2) }
        val packages = (JsonSlurper().parseText(cargo("metadata", "--format-version", "1")) as Map<*, *>)["packages"] as List<*>
        for (crate in packages.map { it as Map<*, *> }) {
            val name = "${crate["name"]}"
            // Ours have no source.
            if (crate["source"] == null || listOf(name, "${crate["version"]}") !in linked) continue
            val licence = "${crate["license"]}".replace("/", " OR ")
            val files = File("${crate["manifest_path"]}").parentFile.walk()
                .filter { it.isFile && it.name.matches(Regex("(?i)(un)?licen[cs]e([-.].+)?|copying|copyright.*")) }.sorted().toList()
            val mit = files.filter { "MIT" in licence && "MIT" in it.name }
            when {
                mit.isNotEmpty() -> write("$name, MIT", mit.first().readText())
                files.isNotEmpty() -> write("$name, $licence", *files.map { it.readText() }.toTypedArray())
                else -> throw GradleException("$name has no licence file")
            }
        }
    }
}
val licences = tasks.register<Licences>("licences") {
    repository = workspace
    for (path in listOf("LICENSE", "NOTICE", "Cargo.lock", "crates/crabplay-core/LICENSES")) sources.from(workspace.resolve(path))
    // What it uses of the crates.
    sources.from(fileTree(workspace.resolve("crates")) { include("*/Cargo.toml", "*/LICENSE-*") })
    output = layout.buildDirectory.dir("assets/licences")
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
