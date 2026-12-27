package io.github.crabplay

import androidx.activity.ComponentActivity
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsFocused
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertIsSelected
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performImeAction
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.test.swipeDown
import io.github.crabplay.ui.App
import io.github.crabplay.ui.AppActions
import io.github.crabplay.ui.CrabPlayTheme
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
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
        override fun setAddress(address: String?) { done += address }
        override fun start(job: Job) { done += job }
        override fun setMedia(media: Media?) { home = home.copy(media = media) }
        override fun answerExplanation(allow: Boolean) { done += allow }
        override fun cancelStart() { done += "cancel" }
        override fun answerPin(pin: String) { done += pin }
        override fun stop() { done += "stop" }
        override fun dismiss() { state = State.Idle }
        override fun setOptions(options: Options) { this@AppTest.options = options }
        override fun allowSound() { done += "sound" }
        override fun lookNearby(on: Boolean) { done += "nearby" }
        override fun remove(obstacle: Obstacle) { done += obstacle }
        override fun openBuiltIn() { done += "built-in" }
    }

    private fun show() = rule.setContent {
        CrabPlayTheme { App(state, home, options, address = null, soundBlocked = false, explained = emptySet(), actions) }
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
        click("Receiver not listed?")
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
        rule.onNodeWithText("Looking for receivers…").assertIsDisplayed()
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
        home = home.copy(lastUsed = TV.id, obvious = TV)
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
        home = Home(listOf(TV, bed), lastUsed = "Bedroom", media = Media(Kind.VIDEO))
        show()
        rule.onNodeWithText("Last used").assertIsDisplayed()
        assertTrue(bed.matches(bed.id))
        assertFalse(TV.matches(home.lastUsed) || bed.matches(null))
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

    private companion object {
        val TV = Receiver("tv", "Living Room")
        val BED = Receiver("bed", "Bedroom", needs = Kind.entries.associateWith { Need.PIN })
        val SCREEN = Job(Media(Kind.SCREEN), TV)
    }
}
