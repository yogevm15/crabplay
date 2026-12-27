package io.github.crabplay

import android.app.Application
import android.content.Context
import androidx.core.content.edit
import androidx.lifecycle.SavedStateHandle
import androidx.test.core.app.ApplicationProvider
import java.net.ServerSocket
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.take
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.test.runTest
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.shadows.ShadowLooper.idleMainLooper
import org.robolectric.shadows.ShadowToast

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
    fun `a receiver at an address is missing once it does not answer twice`() = runTest {
        val unknown = Receiver("10.0.0.7", "10.0.0.7")
        val tv = Receiver("10.0.0.7", "Projector", mapOf(Kind.SCREEN to listOf(Protocol.CAST)))
        val gone = tv.copy(missing = true)
        val answers = ArrayDeque(listOf(null, tv, null, tv, null, null, tv))
        val seen = watch(null, unknown) { answers.removeFirst() }.take(8).toList()
        assertEquals(listOf(unknown, unknown.copy(missing = true), tv, tv, tv, tv, gone, tv), seen)
        // It is still there when the list is shown again.
        assertEquals(listOf(tv, tv, gone), watch(tv, unknown) { null }.take(3).toList())
    }

    @Test
    fun `the search nearby goes on when Android had ended the app`() {
        val saved = SavedStateHandle()
        MainViewModel(app, saved).lookNearby(true)
        val nearby = WifiDirect.of(app)
        nearby.want(false)
        MainViewModel(app, saved)
        assertTrue(nearby.state.value.wanted)
        MainViewModel(app, saved).lookNearby(false)
        MainViewModel(app, saved)
        assertFalse(nearby.state.value.wanted)
    }

    @Test
    fun `a choice that was not kept is not shown`() {
        val address = "127.0.0.1:${ServerSocket(0).use { it.localPort }}"
        val model = MainViewModel(app, SavedStateHandle())
        model.addAddress(address)
        val home = await(model) { home -> home.receivers.any { it.id == address } }
        val kept = model.choose(home.receivers.single { it.id == address }, Protocol.CAST)
        await(model) { ShadowToast.shownToastCount() > 0 && it.receivers.none { tv -> tv.chosen != null } }
        assertFalse(runBlocking { kept.await() })
        assertEquals("The choice could not be saved. Turn on $address first.", ShadowToast.getTextOfLatestToast())
    }

    @Test
    fun `an address that does not answer stays, under the name that it had`() {
        val address = "127.0.0.1:${ServerSocket(0).use { it.localPort }}"
        Preferences(app).addresses = mapOf(address to "Projector")
        val model = MainViewModel(app, SavedStateHandle())
        val home = await(model) { home -> home.receivers.any { it.missing } }
        val projector = home.receivers.single { it.id == address }
        assertEquals("Projector", projector.name)
        assertTrue(projector.can(Kind.SCREEN))
        // Another one does not take its place.
        val other = "127.0.0.2:9"
        model.addAddress(other)
        await(model) { home -> home.selected?.id == other && home.receivers.any { it.id == address } }
        assertEquals(mapOf(address to "Projector", other to null), Preferences(app).addresses)
        model.removeAddress(address)
        await(model) { home -> home.receivers.filter { it.added }.map { it.id } == listOf(other) }
        assertEquals(setOf(other), Preferences(app).addresses.keys)
    }
}
