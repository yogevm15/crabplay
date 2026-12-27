package io.github.crabplay

import android.Manifest.permission.POST_NOTIFICATIONS
import android.Manifest.permission.RECORD_AUDIO
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts.OpenDocument
import androidx.activity.result.contract.ActivityResultContracts.PickVisualMedia
import androidx.activity.result.contract.ActivityResultContracts.RequestMultiplePermissions
import androidx.activity.result.contract.ActivityResultContracts.StartActivityForResult
import androidx.activity.viewModels
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalConfiguration
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.IntentCompat
import androidx.core.net.toUri
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.lifecycleScope
import io.github.crabplay.ui.App
import io.github.crabplay.ui.AppActions
import io.github.crabplay.ui.CrabPlayTheme
import kotlinx.coroutines.launch

/**
 * Shows the app and asks Android for what a session needs: permissions, a
 * file, the screen. What waits for an answer is the model's `pending`.
 */
class MainActivity : ComponentActivity() {

    private val model: MainViewModel by viewModels()
    private val wifiDirect by lazy { WifiDirect.of(this) }
    private var hearsApps by mutableStateOf(false)

    private val permissions = registerForActivityResult(RequestMultiplePermissions()) { answers ->
        model.asked += answers.keys
        updatePermissions()
        next()
    }
    private val screen = registerForActivityResult(StartActivityForResult()) { result ->
        if (result.resultCode == RESULT_OK) start(result.data) else model.cancel()
    }
    private val video = registerForActivityResult(PickVisualMedia(), ::picked)
    private val audio = registerForActivityResult(OpenDocument(), ::picked)

    override fun onCreate(savedInstanceState: Bundle?) {
        installSplashScreen()
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        Native.init(filesDir.absolutePath)
        // The intent is still there after a rotation; its file may have played.
        if (savedInstanceState == null) takeShared(intent)
        setContent {
            // The app draws behind the navigation buttons itself. enableEdgeToEdge turns this on again
            // with every new configuration.
            LaunchedEffect(LocalConfiguration.current) { window.isNavigationBarContrastEnforced = false }
            val state by Controller.state.collectAsStateWithLifecycle()
            val home by model.home.collectAsStateWithLifecycle()
            val options by model.options.collectAsStateWithLifecycle()
            CrabPlayTheme {
                App(state, home, options, soundBlocked = options.sound && !hearsApps, model.explained, actions)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        takeShared(intent)
    }

    override fun onStart() {
        super.onStart()
        updatePermissions()
        // The app itself shows how the last session ended.
        NotificationManagerCompat.from(this).cancel(StreamService.ENDED_ID)
    }

    private fun updatePermissions() {
        hearsApps = isGranted(RECORD_AUDIO)
        wifiDirect.refresh()
    }

    private fun isGranted(permission: String) = checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

    private fun takeShared(intent: Intent) {
        // The list of recent apps starts the activity with its last intent.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        if (intent.action != Intent.ACTION_SEND) return
        val uri = IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java) ?: return
        val kind = if (intent.type?.startsWith("audio/") == true) Kind.AUDIO else Kind.VIDEO
        model.setMedia(Media(kind, uri))
    }

    // -----------------------------------------------------------------------
    // The way to a session: permissions, then a file or the screen, then start

    private fun ask(job: Job) {
        model.pending = job
        model.select(job.receiver)
        val wanted = buildSet {
            if (job.media.kind == Kind.SCREEN && model.options.value.sound) add(RECORD_AUDIO)
            if (Build.VERSION.SDK_INT >= 33) add(POST_NOTIFICATIONS)
        }.filterNot(::isGranted).toSet()
        if (!model.explain(wanted)) next()
    }

    private fun answerExplanation(allow: Boolean) {
        val wanted = model.answered()
        if (allow) permissions.launch(wanted.toTypedArray()) else next()
    }

    private fun next() {
        val media = model.pending?.media ?: return
        when {
            media.kind == Kind.SCREEN ->
                screen.launch(getSystemService(MediaProjectionManager::class.java).createScreenCaptureIntent())
            media.uri != null -> start()
            media.kind == Kind.VIDEO -> video.launch(PickVisualMediaRequest(PickVisualMedia.VideoOnly))
            else -> audio.launch(arrayOf("audio/*"))
        }
    }

    private fun picked(uri: Uri?) {
        val job = model.pending ?: return
        model.pending = uri?.let { job.copy(media = Media(job.media.kind, it)) }
        start()
    }

    private fun start(consent: Intent? = null) {
        val job = model.pending ?: return
        model.pending = null
        model.setMedia(null)
        StreamService.start(this, job, consent)
    }

    // -----------------------------------------------------------------------

    private val actions = object : AppActions {
        override fun select(receiver: Receiver) = model.select(receiver)
        override fun choose(receiver: Receiver, method: Protocol?) {
            model.choose(receiver, method)
        }
        override fun addAddress(address: String) = model.addAddress(address)
        override fun removeAddress(address: String) = model.removeAddress(address)
        override fun start(job: Job) = ask(job)

        override fun startAutomatically(job: Job) {
            lifecycleScope.launch {
                // What it needs was about the other method.
                val receiver = job.receiver.copy(chosen = null, needs = emptyMap())
                if (model.choose(receiver, null).await()) ask(job.copy(receiver = receiver))
            }
        }

        override fun setMedia(media: Media?) = model.setMedia(media)
        override fun answerExplanation(allow: Boolean) = this@MainActivity.answerExplanation(allow)
        override fun cancelStart() = model.cancel()
        override fun answerPin(pin: String) = Controller.answerPin(pin)
        override fun setPlaying(on: Boolean) = Controller.setPlaying(on)
        override fun seek(ms: Long) = Controller.seek(ms)
        override fun skip(ms: Long) = Controller.skip(ms)
        override fun stop() = Controller.stop()
        override fun dismiss() = Controller.dismiss()
        override fun setOptions(options: Options) = model.setOptions(options)

        override fun allowSound() = allow(RECORD_AUDIO)

        override fun lookNearby(on: Boolean) = model.lookNearby(on)

        override fun remove(obstacle: Obstacle) = when (obstacle) {
            Obstacle.NOT_PERMITTED -> allow(*SystemRadio.PERMISSIONS)
            Obstacle.WIFI_OFF -> open(Intent(Settings.Panel.ACTION_WIFI))
            Obstacle.LOCATION_OFF -> open(Intent(Settings.ACTION_LOCATION_SOURCE_SETTINGS))
            Obstacle.SHIZUKU_MISSING, Obstacle.SHIZUKU_OUTDATED -> open(
                Intent(Intent.ACTION_VIEW, "market://details?id=${ShizukuShell.APP}".toUri()),
                Intent(Intent.ACTION_VIEW, "https://shizuku.rikka.app/download/".toUri()),
            )
            Obstacle.SHIZUKU_STOPPED -> wifiDirect.shell.open()
            Obstacle.SHIZUKU_NOT_ALLOWED -> wifiDirect.shell.request()
            Obstacle.ANDROID_TOO_OLD -> {}
        }

        override fun openBuiltIn() = open(Intent(Settings.ACTION_CAST_SETTINGS), Intent(Settings.ACTION_WIRELESS_SETTINGS))
    }

    /** Asks for [wanted] together; the first one is what counts. */
    private fun allow(vararg wanted: String) {
        // Refused for good; only Android's settings help then.
        if (wanted[0] in model.asked && !shouldShowRequestPermissionRationale(wanted[0])) {
            open(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", packageName, null)))
        } else {
            permissions.launch(arrayOf(*wanted))
        }
    }

    /** Opens the first of [screens] that this phone has. */
    private fun open(vararg screens: Intent) {
        for (screen in screens) {
            try {
                return startActivity(screen)
            } catch (e: ActivityNotFoundException) {
                Log.w(Session.TAG, "the phone has no such screen", e)
            }
        }
    }
}
