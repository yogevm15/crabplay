package io.github.crabplay

import android.app.Application
import android.content.Context
import androidx.core.content.edit
import androidx.lifecycle.SavedStateHandle
import androidx.test.core.app.ApplicationProvider
import java.net.ServerSocket
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.shadows.ShadowLooper.idleMainLooper

/** What the model makes of what it remembers, with the real core. */
@RunWith(RobolectricTestRunner::class)
class MainViewModelTest {
    private val app = ApplicationProvider.getApplicationContext<Application>()
    private val screen = MainScope()

    @Before
    fun init() = Native.init(app.filesDir.path)

    @After
    fun leave() {
        screen.cancel()
        Native.discover(false)
        Native.forgetReceivers()
    }

    /** Shows [model] until the list is as [wanted]. */
    private fun await(model: MainViewModel, wanted: (Home) -> Boolean): Home {
        val job = screen.launch { model.home.collect {} }
        val end = System.nanoTime() + 20_000_000_000
        while (!wanted(model.home.value) && System.nanoTime() < end) {
            idleMainLooper()
            Thread.sleep(20)
        }
        job.cancel()
        return model.home.value.also { assertTrue("$it", wanted(it)) }
    }

    @Test
    fun `the receiver used last is known by all that it was known by`() {
        val saved = app.getSharedPreferences("crabplay", Context.MODE_PRIVATE)
        saved.edit { putString("receiver", "Living Room") }
        val tv = Receiver("airplay:Living Room", "Living Room", otherIds = listOf("cast:1", "Living Room"))
        assertTrue(tv.matches(Preferences(app).receiver))
        Preferences(app).receiver = tv.ids
        // AirPlay is off this time, and the TV has another name there.
        assertTrue(Receiver("cast:1", "[TV] Living Room").matches(Preferences(app).receiver))
    }

    @Test
    fun `an address that does not answer stays, under the name that it had`() {
        val address = "127.0.0.1:${ServerSocket(0).use { it.localPort }}"
        with(Preferences(app)) {
            this.address = address
            addressName = "Projector"
        }
        val model = MainViewModel(app, SavedStateHandle())
        val home = await(model) { home -> home.receivers.any { it.missing } }
        val projector = home.receivers.single { it.id == address }
        assertEquals("Projector", projector.name)
        assertTrue(projector.can(Kind.SCREEN))
        model.setAddress(null)
        await(model) { home -> home.receivers.none { it.id == address } }
        assertEquals(null, Preferences(app).addressName)
    }
}
