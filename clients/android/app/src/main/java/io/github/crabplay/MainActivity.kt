package io.github.crabplay

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.WindowInsets
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.RadioButton
import android.widget.RadioGroup
import android.widget.ScrollView
import android.widget.Spinner
import android.widget.TextView
import android.widget.Toast
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

class MainActivity : Activity() {

    private val main = Handler(Looper.getMainLooper())
    private lateinit var receivers: Spinner
    private lateinit var receiversAdapter: ArrayAdapter<String>
    private lateinit var searching: TextView
    private lateinit var status: TextView
    private lateinit var stop: Button
    private lateinit var sendButtons: List<Button>
    private lateinit var fps60: RadioButton
    private lateinit var latency: EditText
    private lateinit var sound: CheckBox
    /** Cleared to end the current discovery thread. */
    private var discovering = AtomicBoolean()
    private var pinDialog: AlertDialog? = null
    /** A file shared from another app; plays once a receiver is known. */
    private var pendingFile: Pair<Controller.Mode, Uri>? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        actionBar?.hide()
        Native.init(filesDir.absolutePath)
        setContentView(buildLayout())
        if (savedInstanceState == null) {
            handleShare(intent)
            askPermissions()
        } else {
            // The intent is still there after a rotation; its file may have played.
            savedInstanceState.getString(STATE_MODE)?.let { mode ->
                pendingFile = Controller.Mode.valueOf(mode) to Uri.parse(savedInstanceState.getString(STATE_URI))
            }
        }
    }

    private fun askPermissions() {
        val wanted = mutableListOf(Manifest.permission.RECORD_AUDIO)
        if (Build.VERSION.SDK_INT >= 33) wanted += Manifest.permission.POST_NOTIFICATIONS
        wanted.removeAll { checkSelfPermission(it) == PackageManager.PERMISSION_GRANTED }
        if (wanted.isNotEmpty()) requestPermissions(wanted.toTypedArray(), REQ_PERMISSIONS)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        pendingFile?.let { (mode, uri) ->
            outState.putString(STATE_MODE, mode.name)
            outState.putString(STATE_URI, uri.toString())
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleShare(intent)
    }

    override fun onResume() {
        super.onResume()
        Controller.onChange = ::showState
        showState()
        startDiscovery()
    }

    override fun onPause() {
        Controller.onChange = null
        discovering.set(false)
        super.onPause()
    }

    override fun onDestroy() {
        // Not cancelled: the activity that replaces this one asks again.
        pinDialog?.dismiss()
        super.onDestroy()
    }

    private fun showState() {
        status.text = Controller.status
        stop.isEnabled = Controller.running
        sendButtons.forEach { it.isEnabled = !Controller.running }
        val receiver = Controller.pinWanted
        if (receiver == null) {
            pinDialog?.dismiss()
            pinDialog = null
        } else if (pinDialog == null) {
            pinDialog = askPin(receiver)
        }
    }

    // -----------------------------------------------------------------------
    // Layout (plain views, no XML)

    private fun dp(v: Int) = (v * resources.displayMetrics.density).toInt()

    private fun section(parent: LinearLayout, title: String) {
        parent.addView(TextView(this).apply {
            text = title
            textSize = 14f
            setPadding(0, dp(20), 0, dp(6))
            setTypeface(typeface, android.graphics.Typeface.BOLD)
        })
    }

    private fun buildLayout(): View {
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(24), dp(20), dp(24))
        }
        col.addView(TextView(this).apply {
            text = getString(R.string.app_name)
            textSize = 26f
        })

        section(col, "Receiver")
        receiversAdapter = ArrayAdapter(this, android.R.layout.simple_spinner_dropdown_item, mutableListOf())
        receivers = Spinner(this).apply { adapter = receiversAdapter }
        col.addView(receivers)
        searching = TextView(this).apply { text = SEARCHING }
        col.addView(searching)
        col.addView(Button(this).apply {
            text = "Add receiver by address"
            setOnClickListener { askAddress() }
        })

        section(col, "Send")
        val screen = Button(this).apply { text = "Share screen"; setOnClickListener { askScreen() } }
        val video = Button(this).apply { text = "Video file"; setOnClickListener { pick("video/*", REQ_VIDEO) } }
        val audio = Button(this).apply { text = "Audio file"; setOnClickListener { pick("audio/*", REQ_AUDIO) } }
        sendButtons = listOf(screen, video, audio)
        sendButtons.forEach { col.addView(it) }

        section(col, "Now")
        status = TextView(this).apply { text = "Idle"; textSize = 16f }
        col.addView(status)
        stop = Button(this).apply {
            text = "Stop"
            isEnabled = false
            setOnClickListener {
                startService(Intent(this@MainActivity, StreamService::class.java).setAction(StreamService.ACTION_STOP))
            }
        }
        col.addView(stop)

        section(col, "Options")
        val fpsGroup = RadioGroup(this).apply { orientation = RadioGroup.HORIZONTAL }
        fps60 = RadioButton(this).apply { text = "60 fps"; id = View.generateViewId() }
        val fps30 = RadioButton(this).apply { text = "30 fps"; id = View.generateViewId() }
        fpsGroup.addView(fps60); fpsGroup.addView(fps30)
        fpsGroup.check(fps60.id)
        col.addView(TextView(this).apply { text = "Screen frame rate" })
        col.addView(fpsGroup)
        val latencyRow = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        latencyRow.addView(TextView(this).apply { text = "Latency ms (0 = automatic) " })
        latency = EditText(this).apply { setText("0"); inputType = InputType.TYPE_CLASS_NUMBER; minEms = 4 }
        latencyRow.addView(latency)
        col.addView(latencyRow)
        sound = CheckBox(this).apply { text = "Send sound"; isChecked = true }
        col.addView(sound)

        return ScrollView(this).apply {
            addView(col)
            // Edge to edge (targetSdk 35+): keep clear of the system bars.
            setOnApplyWindowInsetsListener { v, insets ->
                if (Build.VERSION.SDK_INT >= 30) {
                    val bars = insets.getInsets(WindowInsets.Type.systemBars())
                    v.setPadding(bars.left, bars.top, bars.right, bars.bottom)
                }
                insets
            }
        }
    }

    // -----------------------------------------------------------------------
    // Discovery

    private fun startDiscovery() {
        val active = AtomicBoolean(true)
        discovering = active
        thread(name = "crabplay-discovery") {
            val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val lock = wifi.createMulticastLock("crabplay-discovery")
            while (active.get()) {
                // Not while streaming: it would share the Wi-Fi with the stream.
                if (!Controller.running) {
                    lock.acquire()
                    val found = try {
                        Result.success(Native.discover(2500).toList())
                    } catch (e: RuntimeException) {
                        Result.failure(e)
                    } finally {
                        lock.release()
                    }
                    main.post { if (active.get()) showFound(found) }
                }
                Thread.sleep(3000)
            }
        }
    }

    private fun showFound(found: Result<List<String>>) {
        searching.text = found.exceptionOrNull()?.let { "Discovery failed: ${it.message}" } ?: SEARCHING
        updateReceivers(found.getOrDefault(emptyList()))
    }

    private fun updateReceivers(found: List<String>, select: String? = receivers.selectedItem as String?) {
        val names = (0 until receiversAdapter.count).map { receiversAdapter.getItem(it)!! }
        // Keep receivers seen before (a scan can miss one) and add new ones.
        val merged = (names + found).distinct().sorted()
        if (merged != names) {
            receiversAdapter.clear()
            receiversAdapter.addAll(merged)
        }
        receivers.setSelection(merged.indexOf(select).coerceAtLeast(0))
        searching.visibility = if (merged.isEmpty()) View.VISIBLE else View.GONE
        val shared = pendingFile
        if (shared != null && merged.isNotEmpty() && !Controller.running) {
            pendingFile = null
            startFile(shared.first, shared.second)
        }
    }

    /** A receiver typed in (an IP address or host name): for networks where
     *  mDNS does not reach, like the emulator's. */
    private fun askAddress() {
        val input = EditText(this).apply {
            hint = "192.168.1.20"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
        }
        AlertDialog.Builder(this)
            .setTitle("Receiver address")
            .setView(input)
            .setPositiveButton("Add") { _, _ ->
                val a = input.text.toString().trim()
                if (a.isNotEmpty()) {
                    updateReceivers(listOf(a), select = a)
                }
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun receiver(): String? {
        val r = receivers.selectedItem as String?
        if (r == null) Toast.makeText(this, "No AirPlay receiver found yet", Toast.LENGTH_SHORT).show()
        return r
    }

    // -----------------------------------------------------------------------
    // Starting

    private fun settingsIntent(mode: Controller.Mode, receiver: String) =
        Intent(this, StreamService::class.java)
            .putExtra(StreamService.EXTRA_MODE, mode.name)
            .putExtra(StreamService.EXTRA_RECEIVER, receiver)
            .putExtra(StreamService.EXTRA_FPS, if (fps60.isChecked) 60 else 30)
            .putExtra(StreamService.EXTRA_LATENCY, latency.text.toString().toIntOrNull() ?: 0)
            .putExtra(StreamService.EXTRA_SOUND, sound.isChecked)

    private fun askScreen() {
        if (receiver() == null || Controller.running) return
        val mpm = getSystemService(MediaProjectionManager::class.java)
        startActivityForResult(mpm.createScreenCaptureIntent(), REQ_SCREEN)
    }

    private fun pick(mime: String, req: Int) {
        if (Controller.running) return
        val i = Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType(mime)
        startActivityForResult(i, req)
    }

    private fun startFile(mode: Controller.Mode, uri: Uri) {
        val r = receiver() ?: return
        // The read grant this activity got (picker or share) must travel
        // with the URI to the service: ClipData + the grant flag carry it.
        try {
            startForegroundService(
                settingsIntent(mode, r).apply {
                    putExtra(StreamService.EXTRA_URI, uri)
                    clipData = android.content.ClipData.newRawUri("file", uri)
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                },
            )
        } catch (e: SecurityException) {
            Controller.post("Cannot read that file: ${e.message}")
        }
    }

    private fun handleShare(intent: Intent) {
        // The list of recent apps starts the activity with its last intent.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        if (intent.action != Intent.ACTION_SEND) return
        val uri = intent.parcelable<Uri>(Intent.EXTRA_STREAM) ?: return
        val mode = if (intent.type?.startsWith("audio/") == true) Controller.Mode.AUDIO else Controller.Mode.VIDEO
        pendingFile = mode to uri
        if (!Controller.running) Controller.post("Looking for a receiver to play the shared file…")
    }

    @Deprecated("startActivityForResult is enough for this app")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (resultCode != RESULT_OK || data == null) return
        when (requestCode) {
            REQ_SCREEN -> {
                val r = receiver() ?: return
                startForegroundService(
                    settingsIntent(Controller.Mode.SCREEN, r)
                        .putExtra(StreamService.EXTRA_RESULT_CODE, resultCode)
                        .putExtra(StreamService.EXTRA_RESULT_DATA, data),
                )
            }
            REQ_VIDEO, REQ_AUDIO -> {
                val uri = data.data ?: return
                val mode = if (requestCode == REQ_AUDIO) Controller.Mode.AUDIO else Controller.Mode.VIDEO
                startFile(mode, uri)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pairing

    private fun askPin(receiver: String): AlertDialog {
        val input = EditText(this).apply { inputType = InputType.TYPE_CLASS_NUMBER }
        val dialog = AlertDialog.Builder(this)
            .setTitle("Pair with $receiver")
            .setMessage("Enter the PIN shown on the TV")
            .setView(input)
            .setPositiveButton("Pair", null)
            .setNegativeButton("Cancel") { dialog, _ -> dialog.cancel() }
            .setOnCancelListener { Controller.answerPin(null) }
            .show()
        // Set here, not in the builder, it does not close the dialog by itself.
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
            val pin = input.text.toString().trim()
            if (pin.isNotEmpty()) {
                Controller.answerPin(pin)
                dialog.dismiss()
            }
        }
        return dialog
    }

    companion object {
        private const val REQ_SCREEN = 1
        private const val REQ_VIDEO = 2
        private const val REQ_AUDIO = 3
        private const val REQ_PERMISSIONS = 4
        private const val STATE_MODE = "pendingMode"
        private const val STATE_URI = "pendingUri"
        private const val SEARCHING = "Looking for AirPlay receivers…"
    }
}
