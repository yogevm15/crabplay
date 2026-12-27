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
    return getString(title, over.job.receiver.name) to getString(hint, over.job.receiver.name)
}

/** Trying again would fail the same way; another file may work. */
val Failure.isAboutFile get() = code == "unreadable" || code == "unplayable"
