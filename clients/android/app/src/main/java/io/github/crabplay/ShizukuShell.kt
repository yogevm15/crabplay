package io.github.crabplay

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager.NameNotFoundException
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.os.IBinder
import android.os.Process
import android.os.RemoteException
import android.util.Log
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import rikka.shizuku.Shizuku

/** The rights of the shell, through [Shizuku](https://github.com/RikkaApps/Shizuku). */
class ShizukuShell(private val context: Context) : Shell {

    override val isInstalled: Boolean
        get() = try {
            context.packageManager.getPackageInfo(APP, 0)
            true
        } catch (_: NameNotFoundException) {
            false
        }

    override val isRunning get() = Shizuku.pingBinder()
    override val isOutdated get() = ask(false) { Shizuku.isPreV11() || Shizuku.getVersion() < VERSION }
    override val isRoot get() = ask(false) { Shizuku.getUid() == Process.ROOT_UID }
    override val isAllowed get() = ask(false) { Shizuku.checkSelfPermission() == PERMISSION_GRANTED }
    override val mayAnnounce
        get() = ask(false) {
            Shizuku.checkRemotePermission("android.permission.CONFIGURE_WIFI_DISPLAY") == PERMISSION_GRANTED
        }

    /** It may end at any moment. */
    private fun <T> ask(otherwise: T, question: () -> T): T = try {
        if (isRunning) question() else otherwise
    } catch (e: RuntimeException) {
        Log.w(TAG, "Shizuku does not answer", e)
        otherwise
    }

    override fun listen(onChange: () -> Unit) {
        Shizuku.addBinderReceivedListenerSticky(onChange)
        Shizuku.addBinderDeadListener(onChange)
        Shizuku.addRequestPermissionResultListener { _, _ -> onChange() }
    }

    override fun request() {
        // Refused for good: only Shizuku itself can change that.
        val refused = ask(true) { Shizuku.shouldShowRequestPermissionRationale() }
        if (refused) open() else ask(Unit) { Shizuku.requestPermission(0) }
    }

    override fun open() {
        val intent = context.packageManager.getLaunchIntentForPackage(APP) ?: return
        context.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    }

    // -----------------------------------------------------------------------
    // The service

    /** The service in a process of the shell that is made for it and ends with it. */
    private inner class Service : ServiceConnection {
        private val args = Shizuku.UserServiceArgs(ComponentName(context, WfdService::class.java))
            .daemon(false)
            .processNameSuffix("wfd")
            // Shizuku mixes up services with the same tag: the end of the last
            // one, which is told late, would be taken for that of a new one.
            .tag("wfd${services.incrementAndGet()}")
            // To be raised with every change of WfdService: one of an older version is then replaced.
            .version(1)
        private val answer = CompletableDeferred<IWfdService>()
        @Volatile var hasEnded = false
            private set
        val hasStarted get() = answer.isCompleted
        val isRunning get() = hasStarted && !hasEnded

        fun start() = Shizuku.bindUserService(args, this)
        /** Also one that is still starting. */
        fun end() = Shizuku.unbindUserService(args, this, true)
        suspend fun await() = answer.await()

        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            answer.complete(IWfdService.Stub.asInterface(binder))
        }

        override fun onServiceDisconnected(name: ComponentName) {
            hasEnded = true
        }
    }

    private val services = AtomicInteger()
    @Volatile private var service: Service? = null

    /** Null if it cannot be reached. */
    private suspend fun <T> use(question: (IWfdService) -> T): T? = withContext(Dispatchers.IO) {
        try {
            withTimeoutOrNull(START_MS) {
                val current = service?.takeUnless { it.hasEnded } ?: Service().also { service = it }
                if (!current.hasStarted) current.start()
                current.await()
            }?.let(question)
        } catch (e: RemoteException) {
            Log.w(TAG, "the service of the shell has ended", e)
            null
        } catch (e: RuntimeException) {
            Log.w(TAG, "the service of the shell does not start", e)
            null
        }
    }

    override suspend fun announce(port: Int) = use { it.announce(port) } ?: false

    override suspend fun setStreaming(on: Boolean) {
        if (service?.isRunning == true) use { it.setStreaming(on) }
    }

    override suspend fun silence() {
        val last = service ?: return
        if (last.isRunning) use { it.silence() }
        // Nothing keeps rights that it does not need.
        service = null
        ask(Unit) { last.end() }
    }

    companion object {
        /** The package of Shizuku. */
        const val APP = "moe.shizuku.privileged.api"
        /** The first that gives a service a context. */
        private const val VERSION = 13
        private const val START_MS = 10_000L
        private const val TAG = "crabplay"
    }
}
