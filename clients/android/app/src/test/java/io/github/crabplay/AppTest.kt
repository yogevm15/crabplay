package io.github.crabplay

import android.os.SystemClock
import android.text.format.DateUtils.formatElapsedTime
import androidx.activity.ComponentActivity
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.assert
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsFocused
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertIsSelected
import androidx.compose.ui.test.hasScrollAction
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasStateDescription
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performImeAction
import androidx.compose.ui.test.performKeyInput
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performSemanticsAction
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.pressKey
import androidx.compose.ui.test.swipeDown
import io.github.crabplay.ui.App
import io.github.crabplay.ui.AppActions
import io.github.crabplay.ui.CrabPlayTheme
import io.github.crabplay.ui.unwrapped
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** What the screens say and do for each state. */
@RunWith(RobolectricTestRunner::class)
class AppTest {
    @get:Rule val rule = createAndroidComposeRule<ComponentActivity>()

    private var state by mutableStateOf<State>(State.Idle)
    private var home by mutableStateOf(Home())
    private var options by mutableStateOf(Options())
    /** The calls to [AppActions]. */
    private val done = mutableListOf<Any?>()

    private val actions = object : AppActions {
        override fun select(receiver: Receiver) { home = home.copy(selected = receiver) }
        override fun choose(receiver: Receiver, method: Protocol?) { done += receiver.id to method }
        override fun addAddress(address: String) { done += address }
        override fun removeAddress(address: String) { done += "remove $address" }
        override fun start(job: Job) { done += job }
        override fun startAutomatically(job: Job) { done += "automatic" to job }
        override fun setMedia(media: Media?) { home = home.copy(media = media) }
        override fun answerExplanation(allow: Boolean) { done += allow }
        override fun cancelStart() { done += "cancel" }
        override fun answerPin(pin: String) { done += pin }
        override fun setPlaying(on: Boolean) {
            done += if (on) "play" else "pause"
            wish { it.setPlaying(on) }
        }
        override fun seek(ms: Long) {
            done += ms
            wish { it.seek(ms) }
        }
        override fun skip(ms: Long) {
            done += "skip $ms"
            wish { it.seek(it.afterJump(ms, SystemClock.elapsedRealtime())!!) }
        }
        override fun stop() { done += "stop" }
        override fun dismiss() { state = State.Idle }
        override fun setOptions(options: Options) { this@AppTest.options = options }
        override fun allowSound() { done += "sound" }
        override fun lookNearby(on: Boolean) { home = home.copy(nearby = home.nearby.copy(wanted = on)) }
        override fun remove(obstacle: Obstacle) { done += obstacle }
        override fun openBuiltIn() { done += "built-in" }
    }

    /** As [Controller] does it. */
    private fun wish(change: (Phase.Remote) -> Phase.Remote) {
        val running = state as State.Running
        state = running.copy(phase = change(running.phase as Phase.Remote))
    }

    private fun show() = rule.setContent {
        CrabPlayTheme { App(state, home, options, soundBlocked = false, explained = emptySet(), actions) }
    }

    private fun click(text: String) = rule.onNodeWithText(text).performClick()

    @Test
    fun `where to, then what`() {
        home = Home(listOf(TV, BED))
        show()
        rule.onNodeWithText("Needs a PIN").assertIsDisplayed()
        rule.onNodeWithContentDescription("2 receivers found").assertIsDisplayed()
        click("Bedroom")
        rule.onNodeWithText("Bedroom").assertIsSelected()
        rule.onNodeWithContentDescription("2 receivers found, Bedroom selected").assertIsDisplayed()
        click("Share screen")
        assertEquals(listOf(Job(Media(Kind.SCREEN), BED)), done)
    }

    @Test
    fun `without a receiver it asks for one`() {
        show()
        click("Play music")
        rule.onNodeWithText("Play on").assertIsDisplayed()
        home = home.copy(receivers = listOf(TV, BED))
        click("Bedroom")
        assertEquals(listOf(Job(Media(Kind.AUDIO), BED)), done)
        rule.onNodeWithContentDescription("Cancel").performClick()
        rule.onNodeWithText("Share screen").assertIsDisplayed()
    }

    @Test
    fun `a missing receiver gets help, too`() {
        home = Home(listOf(TV), TV)
        show()
        rule.onNodeWithText("Still looking…").assertIsDisplayed()
        home = home.copy(late = true)
        click("TV or speaker not listed?")
        rule.onNodeWithText("Is a VPN active?").assertIsDisplayed()
    }

    @Test
    @Config(qualifiers = "w320dp-h480dp")
    fun `a small phone shows the selected receiver and scrolls`() {
        val many = List(9) { Receiver("$it", "Room $it") }
        home = Home(many, many[7])
        show()
        rule.onNodeWithText("Room 7").assertIsDisplayed()
        rule.onNodeWithText("Room 7").performTouchInput { swipeDown(startY = 0f, endY = 3000f) }
        rule.onNodeWithText("Room 0").assertIsDisplayed()
    }

    @Test
    fun `helps when nothing is found`() {
        show()
        rule.onNodeWithText("Looking for TVs and speakers…").assertIsDisplayed()
        home = Home(late = true)
        rule.onNodeWithText("Is a VPN active?").assertIsDisplayed()
        rule.onNodeWithText("Connect by address").performScrollTo().performClick()
        rule.onNode(hasSetTextAction()).performTextInput("192,168")
        click("Add")
        rule.onNodeWithText("Enter an address like 192.168.1.20").assertIsDisplayed()
        assertEquals(emptyList<Any>(), done)
        rule.onNode(hasSetTextAction()).performTextInput(".1.34")
        click("Add")
        assertEquals(listOf("192.168.1.34"), done)
    }

    @Test
    fun `a receiver that was added can be removed, also when it does not answer`() {
        val projector = Receiver("192.168.1.34", "Projector", added = true, missing = true)
        home = Home(listOf(TV, projector), selected = projector)
        show()
        rule.onNodeWithContentDescription("Options for Projector").performClick()
        rule.onAllNodesWithText("Automatic (recommended)").assertCountEquals(0)
        click("Remove")
        // Not one that the search has found.
        val ways = Kind.entries.associateWith { listOf(Protocol.AIRPLAY, Protocol.DLNA) }
        home = Home(listOf(TV.copy(protocols = ways), projector.copy(protocols = ways, missing = false)))
        rule.onNodeWithContentDescription("How to connect to Projector").performClick()
        rule.onNodeWithText("Automatic (recommended)").assertExists()
        click("Remove")
        rule.onNodeWithContentDescription("How to connect to Living Room").performClick()
        rule.onAllNodesWithText("Remove").assertCountEquals(0)
        assertEquals(List(2) { "remove 192.168.1.34" }, done)
    }

    @Test
    fun `a shared file asks where to`() {
        val film = Media(Kind.VIDEO, title = "Norway")
        home = Home(listOf(TV, BED), selected = TV, media = film)
        show()
        rule.onNodeWithText("Norway").assertIsDisplayed()
        rule.onAllNodesWithText("Share screen").assertCountEquals(0)
        assertEquals(emptyList<Any>(), done)
        click("Bedroom")
        assertEquals(listOf(Job(film, BED)), done)
    }

    @Test
    fun `a shared file plays at once only where the last one did`() {
        val film = Media(Kind.VIDEO, title = "Norway")
        home = Home(listOf(TV), selected = TV, media = film)
        show()
        rule.waitForIdle()
        assertEquals(emptyList<Any>(), done)
        home = home.copy(lastUsed = TV.ids, obvious = TV)
        rule.waitForIdle()
        assertEquals(listOf(Job(film, TV)), done)
        // The user said no to something; no second try.
        home = home.copy(media = film.copy(title = "Sweden"))
        rule.waitForIdle()
        assertEquals(1, done.size)
    }

    @Test
    fun `the receiver used last is known by what older versions saved`() {
        val bed = Receiver("airplay:Bedroom", "Bedroom", otherIds = listOf("Bedroom"))
        home = Home(listOf(TV, bed), lastUsed = setOf("Bedroom"), media = Media(Kind.VIDEO))
        show()
        rule.onNodeWithText("Last used").assertIsDisplayed()
        assertTrue(bed.matches(bed.ids))
        assertFalse(TV.matches(home.lastUsed) || bed.matches(emptySet()))
    }

    @Test
    fun `says one thing about a receiver, by what is sent`() {
        fun tv(vararg methods: Protocol) = Receiver("tv", "TV", Kind.entries.associateWith { methods.toList() })
        val airplay = tv(Protocol.AIRPLAY, Protocol.DLNA)
        fun allNeed(need: Need) = Kind.entries.associateWith { need }
        val resources = rule.activity.resources
        for ((receiver, kind, note) in listOf(
            Triple(TV, null, null),
            Triple(TV.copy(missing = true), null, "Not found right now"),
            Triple(SPEAKER, null, "Music only"),
            Triple(SPEAKER, Kind.VIDEO, "Music only"),
            Triple(SPEAKER, Kind.AUDIO, null),
            Triple(tv(Protocol.DLNA), null, "Screen several seconds behind"),
            Triple(tv(Protocol.DLNA), Kind.SCREEN, "Screen several seconds behind"),
            Triple(tv(Protocol.DLNA), Kind.VIDEO, null),
            Triple(airplay, null, null),
            Triple(airplay.copy(chosen = Protocol.DLNA), null, "Using DLNA"),
            // It does not speak that any more.
            Triple(airplay.copy(chosen = Protocol.CAST), null, null),
            Triple(airplay.copy(needs = allNeed(Need.PIN)), null, "Needs a PIN"),
            Triple(airplay.copy(needs = mapOf(Kind.SCREEN to Need.PIN)), null, "Needs a PIN for the screen"),
            Triple(airplay.copy(needs = mapOf(Kind.SCREEN to Need.PIN)), Kind.SCREEN, "Needs a PIN"),
            Triple(airplay.copy(needs = mapOf(Kind.SCREEN to Need.PIN)), Kind.VIDEO, null),
            Triple(BEAMER, null, "Nearby, not on your network"),
        )) {
            assertEquals("$receiver for $kind", note, resources.note(receiver, kind))
        }
    }

    @Test
    fun `a speaker only takes music, and the app says so`() {
        home = Home(listOf(TV, SPEAKER), SPEAKER)
        show()
        rule.onNodeWithText("Kitchen only plays music").assertIsDisplayed()
        rule.onNodeWithText("Share screen").assertIsNotEnabled()
        rule.onNodeWithText("Play video").assertIsNotEnabled()
        click("Play music")
        assertEquals(listOf(Job(Media(Kind.AUDIO), SPEAKER)), done)
        click("Living Room")
        rule.onAllNodesWithText("Kitchen only plays music").assertCountEquals(0)
        rule.onNodeWithText("Share screen").assertIsEnabled()
        home = home.copy(media = Media(Kind.VIDEO))
        rule.onNodeWithText("Kitchen").assertIsNotEnabled()
        home = home.copy(media = Media(Kind.AUDIO))
        rule.onNodeWithText("Kitchen").assertIsEnabled()
    }

    @Test
    fun `how to connect is only asked where there is a choice`() {
        val both = TV.copy(protocols = Kind.entries.associateWith { listOf(Protocol.CAST, Protocol.AIRPLAY) })
        home = Home(listOf(both, SPEAKER), both)
        show()
        rule.onAllNodesWithContentDescription("How to connect to Kitchen").assertCountEquals(0)
        rule.onNodeWithContentDescription("How to connect to Living Room").performClick()
        rule.onNodeWithText("Automatic (recommended)").assertIsSelected()
        click("Google Cast")
        rule.onAllNodesWithText("Automatic (recommended)").assertCountEquals(0)
        home = Home(listOf(both.copy(chosen = Protocol.CAST), SPEAKER), both)
        rule.onNodeWithText("Using Google Cast").assertIsDisplayed()
        rule.onNodeWithContentDescription("How to connect to Living Room").performClick()
        click("Automatic (recommended)")
        assertEquals(listOf("tv" to Protocol.CAST, "tv" to null), done)
    }

    @Test
    fun `a shared file does not replace a session by itself`() {
        state = State.Running(SCREEN)
        home = Home(listOf(TV), TV, media = Media(Kind.VIDEO), obvious = TV)
        show()
        rule.onNodeWithText("Play on").assertIsDisplayed()
        assertEquals(emptyList<Any>(), done)
    }

    @Test
    fun `a PIN may have any length`() {
        state = State.Running(SCREEN, Phase.Pairing())
        show()
        rule.onNodeWithText("Pair").assertIsNotEnabled()
        rule.onNode(hasSetTextAction()).assertIsFocused()
        // Arabic digits, and what is not a digit.
        rule.onNode(hasSetTextAction()).performTextInput("48 15-16٢٣")
        rule.onNode(hasSetTextAction()).performImeAction()
        assertEquals(listOf("48151623"), done)
    }

    @Test
    fun `a running session shows its state and stops`() {
        val playing = Phase.Playing(startedAt = 0, rates = Rates(59.7, 8.1, 3))
        state = State.Running(SCREEN)
        show()
        rule.onNodeWithText("Connecting to Living Room").assertIsDisplayed()
        click("Cancel")
        state = State.Running(SCREEN, playing)
        rule.onNodeWithText("Running smoothly").assertIsDisplayed()
        rule.onAllNodesWithText("Data rate").assertCountEquals(0)
        click("Details")
        rule.onNodeWithText("8.1 Mbit/s", useUnmergedTree = true).assertExists()
        state = State.Running(SCREEN, playing.copy(health = Health.RECONNECTING))
        rule.onNodeWithText("Connection lost. Reconnecting…").assertExists()
        click("Stop")
        assertEquals(listOf("stop", "stop"), done)
    }

    @Test
    fun `the time of a film stands still while the receiver is away`() {
        val film = Job(Media(Kind.VIDEO, title = "Norway"), TV)
        val minuteAgo = SystemClock.elapsedRealtime() - 60_000
        val playing = Phase.Playing(minuteAgo, Health.RECONNECTING, durationMs = 180_000, seenMs = 42_000)
        state = State.Running(film, playing)
        show()
        rule.onNodeWithText("00:42 / 03:00").assertIsDisplayed()
        state = State.Running(film, playing.copy(health = Health.SMOOTH))
        rule.onNodeWithText("01:00 / 03:00").assertIsDisplayed()
        // The screen goes on.
        state = State.Running(SCREEN, playing.copy(durationMs = null))
        rule.onNodeWithText("01:00").assertIsDisplayed()
    }

    @Test
    fun `says when somebody has to allow it on the TV, and how late the picture is`() {
        state = State.Running(SCREEN, Phase.Connecting(asks = true))
        show()
        rule.onNodeWithText("Allow CrabPlay on your TV").assertIsDisplayed()
        state = State.Running(SCREEN, Phase.Playing(startedAt = 0))
        rule.onAllNodesWithText("behind", substring = true).assertCountEquals(0)
        state = State.Running(SCREEN, Phase.Playing(startedAt = 0, behindMs = 3_400))
        rule.onNodeWithText("About 3 seconds behind").assertIsDisplayed()
        state = State.Running(SCREEN, Phase.Playing(startedAt = 0, behindMs = 600))
        rule.onNodeWithText("About 1 second behind").assertIsDisplayed()
        // Nobody notices with a film.
        state = State.Running(Job(Media(Kind.VIDEO), TV), Phase.Playing(startedAt = 0, behindMs = 3_400))
        rule.onAllNodesWithText("behind", substring = true).assertCountEquals(0)
    }

    @Test
    fun `a TV that shows the picture later is not said to be running smoothly before`() {
        state = State.Running(SCREEN, Phase.Playing(startedAt = 0, Health.STARTING))
        show()
        rule.onNodeWithText("Starting on the TV…").assertIsDisplayed()
        rule.onAllNodesWithText("Running smoothly").assertCountEquals(0)
    }

    @Test
    fun `a file that the receiver plays has the controls of a player`() {
        fun there(state: Playback.State, seekable: Boolean = true) =
            State.Running(Job(Media(Kind.VIDEO, title = "Norway"), TV), Phase.Remote(Playback(state, 60_000, 180_000, seekable)))
        state = there(Playback.State.PLAYING)
        show()
        rule.onNodeWithText("Playing on Living Room").assertIsDisplayed()
        rule.onAllNodesWithText("Details").assertCountEquals(0)
        rule.onNodeWithContentDescription("Pause").performClick()
        rule.onNodeWithContentDescription("Forward 10 seconds").performClick()
        // The receiver is not there yet.
        rule.onNodeWithContentDescription("Forward 10 seconds").performClick()
        rule.onNodeWithContentDescription("Position")
            .assert(hasStateDescription("01:20 of 03:00"))
            .performSemanticsAction(SemanticsActions.SetProgress) { assertTrue(it(120_000f)) }
        assertEquals(listOf<Any>("pause", "skip 10000", "skip 10000", 120_000L), done)
        done.clear()

        state = there(Playback.State.PAUSED)
        rule.onNodeWithText("Paused on Living Room").assertIsDisplayed()
        rule.onNodeWithContentDescription("Play").performClick()
        state = there(Playback.State.PLAYING, seekable = false)
        rule.onAllNodesWithContentDescription("Forward 10 seconds").assertCountEquals(0)
        rule.onNodeWithContentDescription("Position").assert(hasStateDescription("01:00 of 03:00"))
        click("Stop")
        assertEquals(listOf<Any>("play", "stop"), done)
    }

    @Test
    fun `the keyboard plays, too`() {
        state = State.Running(SCREEN, Phase.Remote(Playback(Playback.State.PLAYING, 60_000, 180_000, seekable = true)))
        show()
        rule.onRoot().performKeyInput {
            pressKey(Key.Spacebar)
            pressKey(Key.DirectionLeft)
            pressKey(Key.DirectionRight)
        }
        assertEquals(listOf<Any>("pause", "skip -10000", "skip 10000"), done)
    }

    @Test
    fun `the finger on the bar is not moved, and tells the receiver when it lets go`() {
        fun at(ms: Long) = State.Running(SCREEN, Phase.Remote(Playback(Playback.State.PAUSED, ms, 200_000, seekable = true)))
        state = at(20_000)
        show()
        val bar = rule.onNodeWithContentDescription("Position")
        bar.performTouchInput { down(centerLeft) }
        bar.performTouchInput { moveTo(center) }
        val there = bar.fetchSemanticsNode().config[SemanticsProperties.StateDescription]
        state = at(21_000)
        bar.assert(hasStateDescription(there))
        assertEquals(emptyList<Any>(), done)
        bar.performTouchInput { up() }
        assertEquals(there, "${formatElapsedTime(done.single() as Long / 1000)} of 03:20")
        bar.assert(hasStateDescription(there))
    }

    @Test
    fun `a paused film stays paused while the connection is lost, and can be told to play on`() {
        val paused = Phase.Remote(Playback(Playback.State.PAUSED, 60_000, 180_000, seekable = true))
        state = State.Running(SCREEN, paused.follow(Playback(Playback.State.RECONNECTING, 60_000, 180_000, seekable = true)))
        show()
        rule.onNodeWithText("Connection lost. Reconnecting…").assertIsDisplayed()
        rule.onNodeWithContentDescription("Play").performClick()
        rule.onNodeWithContentDescription("Pause").assertIsDisplayed()
        assertEquals(listOf<Any>("play"), done)
    }

    @Test
    fun `the time goes on between the reports`() {
        val at = SystemClock.elapsedRealtime()
        val playback = Playback(Playback.State.PLAYING, 60_000, 180_000, seekable = true, atMs = at)
        state = State.Running(SCREEN, Phase.Remote(playback))
        show()
        val bar = rule.onNodeWithContentDescription("Position")
        bar.assert(hasStateDescription("01:00 of 03:00"))
        SystemClock.setCurrentTimeMillis(SystemClock.uptimeMillis() + 1_200)
        rule.mainClock.advanceTimeBy(1_000)
        bar.assert(hasStateDescription("01:01 of 03:00"))
    }

    @Test
    fun `a receiver nearby gets its steps first, then the job goes on`() {
        fun needs(vararg obstacles: Obstacle) { home = home.copy(nearby = home.nearby.copy(obstacles = obstacles.toList())) }
        home = Home(listOf(TV, BEAMER), BEAMER, nearby = Nearby(exists = true))
        needs(Obstacle.NOT_PERMITTED, Obstacle.SHIZUKU_MISSING)
        show()
        click("Share screen")
        rule.onNodeWithText("Install Shizuku").assertExists()
        rule.onNodeWithText("Allow").performScrollTo().performClick()
        needs(Obstacle.SHIZUKU_MISSING)
        rule.onAllNodesWithContentDescription("Done").assertCountEquals(1)
        rule.onNodeWithText("Get Shizuku").performScrollTo().performClick()
        needs(Obstacle.SHIZUKU_STOPPED)
        rule.onNodeWithText("Open Shizuku").performScrollTo().performClick()
        needs(Obstacle.SHIZUKU_NOT_ALLOWED)
        rule.onAllNodesWithContentDescription("Done").assertCountEquals(3)
        assertTrue(home.nearby.wanted)
        needs()
        rule.waitForIdle()
        rule.mainClock.advanceTimeBy(1_000)
        rule.onAllNodesWithText("Install Shizuku").assertCountEquals(0)
        val job = Job(Media(Kind.SCREEN), BEAMER)
        assertEquals(listOf(Obstacle.NOT_PERMITTED, Obstacle.SHIZUKU_MISSING, Obstacle.SHIZUKU_STOPPED, job), done)
    }

    @Test
    fun `waits until a receiver nearby is found again`() {
        home = Home(listOf(BEAMER), BEAMER, nearby = Nearby(exists = true, obstacles = listOf(Obstacle.WIFI_OFF)))
        show()
        click("Share screen")
        home = Home(listOf(TV), nearby = Nearby(exists = true, wanted = true))
        rule.onNodeWithText("Looking for Beamer…").assertExists()
        rule.mainClock.advanceTimeBy(16_000)
        rule.onNodeWithText("Make sure that it’s on, near", substring = true).assertExists()
        assertEquals(emptyList<Any>(), done)
        // Better known by now.
        val beamer = BEAMER.copy(id = "miracast:03", otherIds = listOf(BEAMER.id))
        home = home.copy(receivers = listOf(TV, beamer))
        rule.waitForIdle()
        rule.mainClock.advanceTimeBy(1_000)
        rule.onAllNodesWithText("Looking for Beamer…").assertCountEquals(0)
        assertEquals(listOf(Job(Media(Kind.SCREEN), beamer)), done)

        // Nothing is in the way, but it has gone meanwhile.
        home = home.copy(receivers = listOf(TV))
        state = State.Over(Job(Media(Kind.SCREEN), beamer), Failure("direct-failed", ""))
        click("Try again")
        rule.onNodeWithText("Looking for Beamer…").assertExists()
        assertEquals(1, done.size)
    }

    @Test
    fun `offers the phone's own Miracast first, and nothing where nothing helps`() {
        home = Home(listOf(TV), TV, nearby = Nearby(exists = true, obstacles = listOf(Obstacle.NOT_PERMITTED), builtIn = true))
        show()
        click("Look for Miracast devices nearby")
        rule.onAllNodesWithText("Install Shizuku").assertCountEquals(0)
        rule.onNodeWithText("Use CrabPlay instead").performScrollTo().performClick()
        rule.onNodeWithText("Install Shizuku").assertExists()
        home = home.copy(nearby = home.nearby.copy(obstacles = listOf(Obstacle.ANDROID_TOO_OLD)))
        rule.onNodeWithText("This needs Android 14", substring = true).assertExists()
        rule.onAllNodesWithText("Install Shizuku").assertCountEquals(0)
        assertEquals(emptyList<Any>(), done)
    }

    @Test
    fun `looks nearby only when asked to`() {
        home = Home(listOf(TV), TV)
        show()
        rule.onAllNodesWithText("Look for Miracast devices nearby").assertCountEquals(0)
        home = home.copy(nearby = Nearby(exists = true))
        click("Look for Miracast devices nearby")
        assertTrue(home.nearby.wanted)
        click("Stop looking nearby")
        assertFalse(home.nearby.wanted)
    }

    @Test
    fun `every failure has words of its own`() {
        val resources = rule.activity.resources
        fun words(code: String) = resources.ended(State.Over(SCREEN, Failure(code, "")))
        val codes = listOf("refused", "blocked", "taken", "not-playable") + Obstacle.entries.map { it.code } +
            listOf("direct-busy", "direct-failed")
        for (code in codes) assertNotEquals(code, words("other"), words(code))
        assertEquals("Living Room can’t reach this phone", words("blocked").first)
        val byHand = TV.copy(protocols = mapOf(Kind.SCREEN to listOf(Protocol.AIRPLAY, Protocol.CAST)), chosen = Protocol.CAST)
        fun hint(code: String) = resources.ended(State.Over(Job(Media(Kind.SCREEN), byHand), Failure(code, ""))).second
        assertTrue("You chose Google Cast for it." in hint("unreachable"))
        assertFalse("You chose" in hint("locked"))
    }

    @Test
    fun `offers the automatic way instead of the one chosen by hand, where that may help`() {
        val ways = mapOf(
            Kind.SCREEN to listOf(Protocol.AIRPLAY, Protocol.CAST), Kind.VIDEO to listOf(Protocol.CAST, Protocol.AIRPLAY),
            Kind.AUDIO to listOf(Protocol.CAST),
        )
        val tv = TV.copy(protocols = ways, chosen = Protocol.CAST)
        fun over(code: String, kind: Kind = Kind.SCREEN, on: Receiver = tv) = State.Over(Job(Media(kind), on), Failure(code, ""))
        state = over("blocked")
        show()
        click("Try Automatic")
        click("Try again")
        val job = Job(Media(Kind.SCREEN), tv)
        assertEquals(listOf("automatic" to job, job), done)
        // The other way may take the file.
        for (code in listOf("unplayable", "not-playable")) {
            state = over(code, Kind.VIDEO)
            rule.onNodeWithText("Try Automatic").assertIsDisplayed()
            rule.onNodeWithText("Choose another file").assertIsDisplayed()
        }
        val others = listOf(
            over("connection-lost"), over("unreadable", Kind.VIDEO),
            over("blocked", on = tv.copy(chosen = null)), over("blocked", on = tv.copy(chosen = Protocol.DLNA)),
            // There is only one.
            over("blocked", Kind.AUDIO),
        )
        for (other in others) {
            state = other
            rule.onAllNodesWithText("Try Automatic").assertCountEquals(0)
        }
    }

    @Test
    fun `an error says what to do`() {
        state = State.Over(SCREEN, Failure("unreachable", "connect to 10.0.0.7: refused"))
        show()
        rule.onNodeWithText("Living Room isn’t responding").assertIsDisplayed()
        rule.onAllNodesWithText("connect to 10.0.0.7: refused").assertCountEquals(0)
        click("Details")
        rule.onNodeWithText("connect to 10.0.0.7: refused").assertExists()
        click("Try again")
        assertEquals(listOf(SCREEN), done)
        click("Close")
        rule.onNodeWithText("Share screen").assertIsDisplayed()
    }

    @Test
    fun `a film goes on where it broke off`() {
        val film = Job(Media(Kind.VIDEO, title = "Norway", startMs = 2_354_000), TV)
        state = State.Over(film)
        show()
        click("Continue at 39:14")
        assertEquals(listOf(film), done)
        state = State.Over(film, Failure("not-playable", ""))
        click("Choose another file")
        assertEquals(Job(Media(Kind.VIDEO), TV), done.last())
    }

    @Test
    fun `a file that cannot play is not tried again`() {
        val film = Media(Kind.VIDEO, title = "Norway")
        state = State.Over(Job(film, TV), Failure("unplayable", "no decoder"))
        show()
        click("Choose another file")
        assertEquals(listOf(Job(Media(Kind.VIDEO), TV)), done)
    }

    @Test
    fun `settings change at once`() {
        home = Home(listOf(TV), TV)
        show()
        rule.onNodeWithContentDescription("Settings").performClick()
        click("720p")
        rule.onNodeWithText("Send sound").performScrollTo().performClick()
        rule.onNodeWithText("Long").performScrollTo().performClick()
        assertEquals(Options(lines = 720, latencyMs = 1000, sound = false), options)
        rule.onNodeWithContentDescription("Back").performClick()
        rule.onNodeWithText("Share screen").assertIsDisplayed()
    }

    @Test
    fun `has the licences of what is inside`() {
        show()
        rule.onNodeWithContentDescription("Settings").performClick()
        rule.onNodeWithText("Open-source licences").performScrollTo().performClick()
        val list = rule.onNode(hasScrollAction())
        val files = rule.activity.assets.list("licences")!!.map { it.removeSuffix(".txt") } - "NOTICE"
        // From the repository, and from what cargo has downloaded.
        val some = listOf("opus, BSD-3-Clause", "crabplay-fairplay, LGPL-3.0 (with GPL-3.0)", "ring, Apache-2.0 AND ISC", "bytes, MIT")
        assertTrue("$files", files.containsAll(some))
        for (file in files) list.performScrollToNode(hasText(file.substringBefore(", ")))
        list.performScrollToNode(hasText("openh264"))
        click("openh264")
        rule.onNodeWithText("Copyright (c) 2013, Cisco Systems", substring = true).assertExists()
        list.performScrollToNode(hasText("Notices"))
        click("Notices")
        rule.onNodeWithText("tvpipe", substring = true).assertExists()
        rule.onAllNodesWithText("Windows", substring = true).assertCountEquals(0)
        rule.onNodeWithContentDescription("Back").performClick()
        rule.onNodeWithText("Resolution").assertExists()
    }

    @Test
    fun `texts for a wide screen fit a narrow one`() {
        val text = """
            A sentence that was broken because it is longer than
            the screen of a terminal.
            A title

              * A list that is broken for the very same reason and
                goes on here
              * and here
        """.trimIndent()
        val lines = listOf(
            "A sentence that was broken because it is longer than the screen of a terminal.", "A title", "",
            "  * A list that is broken for the very same reason and goes on here", "  * and here",
        )
        assertEquals(lines, unwrapped(text).lines())
    }

    private companion object {
        val TV = Receiver("tv", "Living Room")
        val SPEAKER = Receiver("speaker", "Kitchen", mapOf(Kind.AUDIO to listOf(Protocol.CAST)))
        val BEAMER = Receiver(
            "miracast:02", "Beamer",
            Kind.entries.associateWith { listOf(Protocol.MIRACAST) }, Kind.entries.associateWith { Need.WIFI_DIRECT },
        )
        val BED = Receiver(
            "bed", "Bedroom", Kind.entries.associateWith { listOf(Protocol.AIRPLAY) }, Kind.entries.associateWith { Need.PIN },
        )
        val SCREEN = Job(Media(Kind.SCREEN), TV)
    }
}
