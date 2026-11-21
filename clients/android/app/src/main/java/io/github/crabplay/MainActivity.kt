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
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.View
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
import kotlin.concurrent.thread

class MainActivity : Activity(), Controller.Listener {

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
    @Volatile private var discovering = false
    private var pendingFile: Pair<Controller.Mode, Uri>? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        actionBar?.hide()
        Native.init(filesDir.absolutePath)
        setContentView(buildLayout())
        handleShare(intent)
        val wanted = listOf(Manifest.permission.POST_NOTIFICATIONS, Manifest.permission.RECORD_AUDIO)
            .filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (wanted.isNotEmpty()) requestPermissions(wanted.toTypedArray(), REQ_PERMISSIONS)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleShare(intent)
    }

    override fun onResume() {
        super.onResume()
        Controller.listener = this
        onStatus(Controller.status, Controller.running)
        startDiscovery()
    }

    override fun onPause() {
        Controller.listener = null
        discovering = false
        super.onPause()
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
        searching = TextView(this).apply { text = "Looking for AirPlay receivers…" }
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
                val bars = insets.getInsets(android.view.WindowInsets.Type.systemBars())
                v.setPadding(bars.left, bars.top, bars.right, bars.bottom)
                insets
            }
        }
    }

    // -----------------------------------------------------------------------
    // Discovery

    private fun startDiscovery() {
        if (discovering) return
        discovering = true
        thread(name = "airplay-discovery") {
            val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val lock = wifi.createMulticastLock("airplay-discovery").apply { setReferenceCounted(false); acquire() }
            try {
                while (discovering) {
                    val found = try {
                        Native.discover(2500).toList()
                    } catch (e: RuntimeException) {
                        main.post { searching.text = "Discovery failed: ${e.message}" }
                        emptyList()
                    }
                    main.post { updateReceivers(found) }
                    Thread.sleep(3000)
                }
            } finally {
                lock.release()
            }
        }
    }

    private fun updateReceivers(found: List<String>) {
        val current = receivers.selectedItem as String?
        val names = (0 until receiversAdapter.count).map { receiversAdapter.getItem(it)!! }
        // Keep receivers seen before (a scan can miss one) and add new ones.
        val merged = (names + found).distinct().sorted()
        if (merged != names) {
            receiversAdapter.clear()
            receiversAdapter.addAll(merged)
            current?.let { receivers.setSelection(merged.indexOf(it).coerceAtLeast(0)) }
        }
        searching.visibility = if (merged.isEmpty()) View.VISIBLE else View.GONE
        // A file shared from another app plays once a receiver is known.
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
                    updateReceivers(listOf(a))
                    receivers.setSelection((0 until receiversAdapter.count).indexOfFirst { receiversAdapter.getItem(it) == a })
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
        val r = receiver() ?: run { pendingFile = mode to uri; return }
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
            status.text = "Cannot read that file: ${e.message}"
        }
    }

    private fun handleShare(intent: Intent?) {
        if (intent?.action != Intent.ACTION_SEND) return
        val uri = intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java) ?: return
        val mode = if (intent.type?.startsWith("audio/") == true) Controller.Mode.AUDIO else Controller.Mode.VIDEO
        pendingFile = mode to uri
        status.text = "Looking for a receiver to play the shared file…"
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
    // Controller.Listener

    override fun onStatus(status: String, running: Boolean) {
        this.status.text = status
        stop.isEnabled = running
        sendButtons.forEach { it.isEnabled = !running }
    }

    override fun onPairingNeeded(receiver: String) {
        thread(name = "airplay-pairing") {
            val h = try {
                Native.pairStart(receiver)
            } catch (e: RuntimeException) {
                main.post { Toast.makeText(this, "Pairing failed: ${e.message}", Toast.LENGTH_LONG).show() }
                return@thread
            }
            try {
                var asked = false
                while (true) {
                    val st = Native.pairState(h)
                    when {
                        st == "pin" && !asked -> {
                            asked = true
                            main.post { askPin(receiver, h) }
                        }
                        st == "done" -> {
                            main.post { Toast.makeText(this, "Paired with $receiver; start again", Toast.LENGTH_LONG).show() }
                            return@thread
                        }
                        st.startsWith("failed") -> {
                            main.post { Toast.makeText(this, "Pairing ${st.removePrefix("failed:")}", Toast.LENGTH_LONG).show() }
                            return@thread
                        }
                    }
                    Thread.sleep(200)
                }
            } finally {
                Thread.sleep(500)
                Native.pairFree(h)
            }
        }
    }

    private fun askPin(receiver: String, handle: Long) {
        val input = EditText(this).apply { inputType = InputType.TYPE_CLASS_NUMBER }
        AlertDialog.Builder(this)
            .setTitle("Pair with $receiver")
            .setMessage("Enter the PIN shown on the TV")
            .setView(input)
            .setPositiveButton("Pair") { _, _ ->
                val pin = input.text.toString()
                thread { runCatching { Native.pairSubmit(handle, pin) } }
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    companion object {
        private const val REQ_SCREEN = 1
        private const val REQ_VIDEO = 2
        private const val REQ_AUDIO = 3
        private const val REQ_PERMISSIONS = 4
    }
}
