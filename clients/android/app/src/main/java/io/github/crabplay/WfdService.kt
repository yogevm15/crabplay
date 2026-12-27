package io.github.crabplay

import android.annotation.SuppressLint
import android.content.AttributionSource
import android.content.Context
import android.content.ContextWrapper
import android.net.wifi.p2p.WifiP2pManager
import android.net.wifi.p2p.WifiP2pManager.ActionListener
import android.net.wifi.p2p.WifiP2pWfdInfo
import android.os.Looper
import android.os.Process
import android.util.Log
import androidx.annotation.Keep
import androidx.annotation.RequiresApi
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import kotlin.system.exitProcess

/**
 * Announces the phone as a Miracast sender, which receivers have to see before
 * they connect to it. Android only lets the system do that and, from 14 on, the
 * shell. So Shizuku runs this in a process of the shell; it makes it by name.
 *
 * Android looks at who opened the channel to the Wi-Fi service, too, so the
 * whole conversation has to take place here.
 */
@Keep
@SuppressLint("MissingPermission", "NewApi") // The shell has them; setWfdInfo was there before 14, but hidden.
class WfdService(context: Context) : IWfdService.Stub() {
    private val manager: WifiP2pManager
    private val channel: WifiP2pManager.Channel

    /** What the phone's own Miracast had announced. */
    private var before: WifiP2pWfdInfo? = null
    private var announced = false
    private var streaming = false

    init {
        val shell = ShellContext(context)
        manager = shell.getSystemService(WifiP2pManager::class.java)
        channel = manager.initialize(shell, Looper.getMainLooper(), null)
    }

    override fun announce(port: Int): Boolean {
        if (before == null) before = current()
        announced = true
        return set(
            WifiP2pWfdInfo().apply {
                isEnabled = true
                deviceType = WifiP2pWfdInfo.DEVICE_TYPE_WFD_SOURCE
                isSessionAvailable = true
                controlPort = port
                maxThroughput = MAX_MBIT
            },
        )
    }

    override fun silence() {
        set(before ?: WifiP2pWfdInfo())
        before = null
        announced = false
    }

    override fun setStreaming(on: Boolean) {
        streaming = on
        try {
            // 1: a Miracast source, 0: none. Not for apps, but here nothing keeps from it.
            WifiP2pManager::class.java.getMethod("setMiracastMode", Int::class.java).invoke(manager, if (on) 1 else 0)
        } catch (e: ReflectiveOperationException) {
            Log.w(TAG, "Wi-Fi goes on searching for networks as always", e)
        }
    }

    /** The app may have died during a session. Android would keep what it was told until it restarts. */
    override fun destroy() {
        if (streaming) setStreaming(false)
        if (announced) silence()
        exitProcess(0)
    }

    private fun current(): WifiP2pWfdInfo? {
        val answer = CompletableFuture<WifiP2pWfdInfo?>()
        manager.requestDeviceInfo(channel) { answer.complete(it?.wfdInfo) }
        // Not what is left of a session that was cut off.
        return answer.await()?.takeIf { it.isEnabled && it.maxThroughput != MAX_MBIT }
    }

    private fun set(info: WifiP2pWfdInfo): Boolean {
        val answer = CompletableFuture<Boolean>()
        try {
            manager.setWfdInfo(
                channel, info,
                object : ActionListener {
                    override fun onSuccess() {
                        answer.complete(true)
                    }

                    override fun onFailure(reason: Int) {
                        Log.w(TAG, "Android does not take the announcement ($reason)")
                        answer.complete(false)
                    }
                },
            )
        } catch (e: SecurityException) {
            Log.w(TAG, "Android does not take the announcement", e)
            return false
        }
        return answer.await() ?: false
    }

    private fun <T> CompletableFuture<T>.await(): T? = completeOnTimeout(null, 3, TimeUnit.SECONDS).get()

    /** Android checks that the name of the app goes with the user it runs as: the shell's, or root. */
    private class ShellContext(context: Context) :
        ContextWrapper(context.createPackageContext("com.android.shell", CONTEXT_IGNORE_SECURITY)) {
        private val name = if (Process.myUid() == Process.ROOT_UID) "root" else "com.android.shell"

        override fun getApplicationContext() = this
        override fun getPackageName() = name
        override fun getOpPackageName() = name
        override fun getAttributionTag(): String? = null

        @RequiresApi(31)
        override fun getAttributionSource() = AttributionSource.Builder(Process.myUid()).setPackageName(name).build()
    }

    private companion object {
        const val TAG = "crabplay"
        /** The bandwidth that is announced; also tells our announcement from the phone's own, which says 50. */
        const val MAX_MBIT = 60
    }
}
