package io.github.crabplay

import androidx.activity.ComponentActivity
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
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
import io.github.crabplay.ui.App
import io.github.crabplay.ui.AppActions
import io.github.crabplay.ui.CrabPlayTheme
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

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
        override fun dropShared() { done += "drop" }
        override fun answerExplanation(allow: Boolean) { done += allow }
        override fun answerPin(pin: String) { done += pin }
        override fun stop() { done += "stop" }
        override fun dismiss() { state = State.Idle }
        override fun setOptions(options: Options) { this@AppTest.options = options }
        override fun allowSound() { done += "sound" }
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
        rule.onNodeWithText("Share screen").assertIsNotEnabled()
        click("Bedroom")
        rule.onNodeWithText("Bedroom").assertIsSelected()
        rule.onNodeWithText("Play music").assertIsEnabled()
        click("Share screen")
        assertEquals(listOf(Job(Media(Kind.SCREEN), BED)), done)
    }

    @Test
    fun `helps when nothing is found`() {
        show()
        rule.onNodeWithText("Looking for receivers…").assertIsDisplayed()
        home = Home(needsHelp = true)
        rule.onNodeWithText("Is a VPN active?").assertIsDisplayed()
        rule.onNodeWithText("Connect by address").performScrollTo().performClick()
        rule.onNode(hasSetTextAction()).performTextInput("192.168")
        click("Add")
        rule.onNodeWithText("Enter an address like 192.168.1.20").assertIsDisplayed()
        assertEquals(emptyList<Any>(), done)
    }

    @Test
    fun `a shared file asks where to`() {
        val film = Media(Kind.VIDEO, title = "Norway")
        home = Home(listOf(TV, BED), selected = TV, shared = film)
        show()
        rule.onNodeWithText("Norway").assertIsDisplayed()
        rule.onAllNodesWithText("Share screen").assertCountEquals(0)
        assertEquals(emptyList<Any>(), done)
        click("Bedroom")
        assertEquals(listOf(Job(film, BED)), done)
    }

    @Test
    fun `a shared file plays at once on the only receiver`() {
        val film = Media(Kind.VIDEO)
        home = Home(listOf(TV), selected = TV, shared = film, single = true)
        show()
        rule.waitForIdle()
        assertEquals(listOf(Job(film, TV)), done)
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
        rule.onNodeWithText("Connection lost, reconnecting…").assertExists()
        click("Stop")
        assertEquals(listOf("stop", "stop"), done)
    }

    @Test
    fun `an error says what to do`() {
        state = State.Over(SCREEN, Failure("unreachable", "connect to 10.0.0.7: refused"))
        show()
        rule.onNodeWithText("Living Room doesn’t answer").assertIsDisplayed()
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
        assertEquals(Options(lines = 720, latencyMs = 500, sound = false), options)
        rule.onNodeWithContentDescription("Back").performClick()
        rule.onNodeWithText("Share screen").assertIsDisplayed()
    }

    private companion object {
        val TV = Receiver("tv", "Living Room")
        val BED = Receiver("bed", "Bedroom", needsPin = true)
        val SCREEN = Job(Media(Kind.SCREEN), TV)
    }
}
