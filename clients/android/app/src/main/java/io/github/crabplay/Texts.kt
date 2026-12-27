package io.github.crabplay

import android.content.res.Resources

/** What plays, as a title. */
fun Resources.playing(media: Media): String = when (media.kind) {
    Kind.SCREEN -> getString(R.string.sharing_screen)
    Kind.VIDEO -> media.title ?: getString(R.string.playing_video)
    Kind.AUDIO -> media.title ?: getString(R.string.playing_music)
}

/** How a session ended, and what to do about it. */
fun Resources.ended(over: State.Over): Pair<String, String> {
    val (title, hint) = when (over.failure?.code) {
        null -> R.string.ended_by_receiver to R.string.ended_by_receiver_text
        "locked" -> R.string.error_locked to R.string.error_locked_text
        "no-receiver", "unreachable" -> R.string.error_unreachable to R.string.error_unreachable_text
        "pairing-rejected" -> R.string.error_pairing to R.string.error_pairing_text
        "pin-missing" -> R.string.error_pin to R.string.error_pin_text
        "pairing-required" -> R.string.error_pair_again to R.string.error_pair_again_text
        "fairplay-required", "unsupported" -> R.string.error_unsupported to R.string.error_unsupported_text
        "connection-lost", "record-closed" -> R.string.error_connection to R.string.error_connection_text
        "refused" -> R.string.error_refused to R.string.error_refused_text
        "blocked" -> R.string.error_blocked to R.string.error_blocked_text
        "taken" -> R.string.error_taken to R.string.error_taken_text
        "not-playable" -> R.string.error_not_playable to R.string.error_not_playable_text
        "unreadable" -> R.string.error_unreadable to R.string.error_unreadable_text
        "unplayable" -> R.string.error_unplayable to R.string.error_unplayable_text
        "wifi-off" -> R.string.error_wifi_off to R.string.error_wifi_off_text
        "needs-permission" -> R.string.error_not_permitted to R.string.error_not_permitted_text
        "location-off" -> R.string.error_location_off to R.string.error_location_off_text
        "needs-shizuku" -> R.string.error_shizuku to R.string.error_shizuku_text
        "needs-android-14" -> R.string.error_android to R.string.error_android_text
        "direct-busy" -> R.string.error_direct_busy to R.string.error_direct_busy_text
        "direct-failed" -> R.string.error_direct to R.string.error_direct_text
        "not-captured" -> R.string.error_not_captured to R.string.error_not_captured_text
        else -> R.string.error_other to R.string.error_other_text
    }
    val receiver = over.job.receiver
    val advice = over.suspect?.let { " " + getString(R.string.chosen_by_hand, it.title) }.orEmpty()
    return getString(title, receiver.name) to getString(hint, receiver.name) + advice
}

/** The way to connect that the user chose, if another one may do better. */
val State.Over.suspect: Protocol?
    get() {
        val ways = job.receiver.protocols[job.media.kind].orEmpty()
        return job.receiver.chosen?.takeIf { it in ways && ways.size > 1 && failure?.code in FAILURES_OF_METHOD }
    }

/** Those that another way to connect may not have. */
private val FAILURES_OF_METHOD = setOf(
    "no-receiver", "unreachable", "blocked", "unsupported", "fairplay-required", "pairing-rejected", "pin-missing",
    // The receiver may play what the phone cannot, or the other way round.
    "not-playable", "unplayable",
    // On the network, the receiver is reached without all that.
    "direct-failed", "direct-busy", "needs-shizuku", "needs-android-14",
)

/** Trying again would fail the same way; another file may work. */
val Failure.isAboutFile get() = code == "unreadable" || code == "unplayable" || code == "not-playable"

/**
 * The one thing to know about [receiver] before [kind] is sent to it, or (null) before that is
 * chosen; null: nothing.
 */
fun Resources.note(receiver: Receiver, kind: Kind?): String? {
    val forMusic = receiver.protocols.keys == setOf(Kind.AUDIO)
    val kinds = kind?.let(::setOf) ?: receiver.protocols.keys
    return when {
        receiver.missing -> getString(R.string.missing)
        receiver.isLocked -> getString(R.string.needs_password)
        forMusic && kind != Kind.AUDIO -> getString(R.string.music_only)
        kind != null && !receiver.can(kind) -> getString(
            when (kind) {
                Kind.SCREEN -> R.string.no_screen
                Kind.VIDEO -> R.string.no_video
                Kind.AUDIO -> R.string.no_music
            },
        )
        kinds.isNotEmpty() && kinds.all { receiver.needs[it] == Need.PIN } -> getString(R.string.needs_pin)
        Kind.SCREEN in kinds && receiver.needs[Kind.SCREEN] == Need.PIN -> getString(R.string.screen_needs_pin)
        receiver.chosen != null && kinds.any { receiver.method(it) == receiver.chosen } -> getString(R.string.using, receiver.chosen.title)
        Kind.SCREEN in kinds && receiver.method(Kind.SCREEN) == Protocol.DLNA -> getString(R.string.screen_behind)
        Need.WIFI_DIRECT in receiver.needs.values -> getString(R.string.not_on_network)
        else -> null
    }
}

/** Why not everything can be sent to [receiver]; null: it can. */
fun Resources.limits(receiver: Receiver): String? {
    val text = when {
        receiver.can(Kind.SCREEN) && receiver.can(Kind.VIDEO) && receiver.can(Kind.AUDIO) -> return null
        !receiver.can(Kind.SCREEN) && !receiver.can(Kind.VIDEO) -> R.string.music_only_why
        !receiver.can(Kind.SCREEN) -> R.string.no_screen_why
        !receiver.can(Kind.VIDEO) -> R.string.no_video_why
        else -> R.string.no_music_why
    }
    return getString(text, receiver.name)
}
