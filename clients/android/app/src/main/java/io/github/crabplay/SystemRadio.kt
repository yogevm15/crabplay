package io.github.crabplay

import android.Manifest.permission.ACCESS_COARSE_LOCATION
import android.Manifest.permission.ACCESS_FINE_LOCATION
import android.Manifest.permission.NEARBY_WIFI_DEVICES
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.content.res.Resources
import android.location.LocationManager
import android.net.MacAddress
import android.net.wifi.WifiManager
import android.net.wifi.WpsInfo
import android.net.wifi.p2p.WifiP2pConfig
import android.net.wifi.p2p.WifiP2pDevice
import android.net.wifi.p2p.WifiP2pManager
import android.net.wifi.p2p.WifiP2pManager.ActionListener
import android.net.wifi.p2p.WifiP2pManager.Channel
import android.net.wifi.p2p.WifiP2pWfdInfo
import android.os.Build
import android.os.Looper
import android.util.Log
import java.net.Inet4Address
import java.net.NetworkInterface
import kotlin.coroutines.resume
import kotlinx.coroutines.suspendCancellableCoroutine

/** Wi-Fi Direct of this phone. */
@SuppressLint("MissingPermission") // Without one, Android only answers that it failed.
class SystemRadio(private val context: Context) : Radio {
    private val manager = context.getSystemService(WifiP2pManager::class.java)
        ?.takeIf { context.packageManager.hasSystemFeature(PackageManager.FEATURE_WIFI_DIRECT) }

    // Before that, Android does not tell who is a receiver.
    override val exists get() = manager != null && Build.VERSION.SDK_INT >= 30
    override val isOn get() = context.getSystemService(WifiManager::class.java).isWifiEnabled
    override val isPermitted get() = context.checkSelfPermission(PERMISSIONS[0]) == PackageManager.PERMISSION_GRANTED
    override val isLocated
        get() = Build.VERSION.SDK_INT >= 33 || context.getSystemService(LocationManager::class.java).isLocationEnabled

    // The makers of phones set it, for what Android itself no longer has.
    @get:SuppressLint("DiscouragedApi")
    override val hasMiracast: Boolean
        get() = with(Resources.getSystem()) {
            val id = getIdentifier("config_enableWifiDisplay", "bool", "android")
            id != 0 && getBoolean(id)
        }

    /** Not before it is needed: opening it switches Wi-Fi Direct on. */
    private var channel: Channel? = null

    @Synchronized
    private fun channel(): Channel = channel ?: manager!!.initialize(context, Looper.getMainLooper(), ::forget)
        .also { channel = it }

    /** Android's Wi-Fi service started anew. */
    @Synchronized
    private fun forget() {
        channel = null
    }

    /** Whether Android accepts it; what comes of it is another matter. */
    private suspend fun done(action: (ActionListener) -> Unit): Boolean = suspendCancellableCoroutine { waiting ->
        action(object : ActionListener {
            override fun onSuccess() = waiting.resume(true)
            override fun onFailure(reason: Int) {
                Log.i(TAG, "Wi-Fi Direct: failed ($reason)")
                waiting.resume(false)
            }
        })
    }

    override suspend fun discover() = done { manager!!.discoverPeers(channel(), it) }

    override suspend fun stopDiscovery() {
        done { manager!!.stopPeerDiscovery(channel(), it) }
    }

    override suspend fun peers(): List<Peer> = suspendCancellableCoroutine { waiting ->
        manager!!.requestPeers(channel()) { found ->
            waiting.resume(found?.deviceList.orEmpty().filter(::isReceiver).map(::Peer))
        }
    }

    override suspend fun connect(peer: Peer, ownerIntent: Int?): Boolean {
        val config = WifiP2pConfig.Builder()
            .setDeviceAddress(MacAddress.fromString(peer.mac))
            // What is remembered of a group often keeps the next one from working.
            .enablePersistentMode(false)
            .build()
        // With KEYPAD Android itself asks for the PIN once the receiver shows one.
        config.wps.setup = if (peer.showsPin) WpsInfo.KEYPAD else WpsInfo.PBC
        config.groupOwnerIntent = ownerIntent ?: AUTOMATIC
        return done { manager!!.connect(channel(), config, it) }
    }

    override suspend fun cancel() {
        done { manager!!.cancelConnect(channel(), it) }
    }

    override suspend fun group(): Group? = suspendCancellableCoroutine { waiting ->
        manager!!.requestGroupInfo(channel()) { group ->
            val members = group?.run { clientList + owner }.orEmpty().mapNotNull { it?.deviceAddress }
            waiting.resume(group?.run { Group(members, `interface`, frequency) })
        }
    }

    override suspend fun removeGroup() {
        done { manager!!.removeGroup(channel(), it) }
    }

    override fun addressOf(group: Group): String? = group.network
        ?.let(NetworkInterface::getByName)
        ?.inetAddresses?.asSequence()?.filterIsInstance<Inet4Address>()?.firstOrNull()?.hostAddress

    companion object {
        private const val TAG = "crabplay"

        /** To ask for together; the first one counts. */
        val PERMISSIONS = when {
            Build.VERSION.SDK_INT >= 33 -> arrayOf(NEARBY_WIFI_DEVICES)
            else -> arrayOf(ACCESS_FINE_LOCATION, ACCESS_COARSE_LOCATION)
        }

        /** Lets Android decide by the Wi-Fi the phone is in; before 12, the receiver is to own the group. */
        private val AUTOMATIC = if (Build.VERSION.SDK_INT >= 31) WifiP2pConfig.GROUP_OWNER_INTENT_AUTO else 0
    }
}

private fun isReceiver(device: WifiP2pDevice): Boolean {
    if (Build.VERSION.SDK_INT < 30) return false
    val info = device.wfdInfo ?: return false
    return info.isEnabled && when (info.deviceType) {
        WifiP2pWfdInfo.DEVICE_TYPE_PRIMARY_SINK, WifiP2pWfdInfo.DEVICE_TYPE_SOURCE_OR_PRIMARY_SINK -> true
        else -> false
    }
}

private fun Peer(device: WifiP2pDevice) = Peer(
    mac = device.deviceAddress,
    name = device.deviceName.orEmpty(),
    isFree = Build.VERSION.SDK_INT >= 30 && device.wfdInfo?.isSessionAvailable == true,
    showsPin = !device.wpsPbcSupported() && device.wpsDisplaySupported(),
    isJoining = device.status == WifiP2pDevice.INVITED || device.status == WifiP2pDevice.CONNECTED,
)
