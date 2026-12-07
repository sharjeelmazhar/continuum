package io.github.sharjeelmazhar.continuum

import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import io.github.sharjeelmazhar.continuum.data.PairedStore
import io.github.sharjeelmazhar.continuum.proto.Crypto
import io.github.sharjeelmazhar.continuum.service.ContinuumService
import io.github.sharjeelmazhar.continuum.service.Link
import io.github.sharjeelmazhar.continuum.service.LinkState
import io.github.sharjeelmazhar.continuum.service.Presence
import io.github.sharjeelmazhar.continuum.ui.App
import io.github.sharjeelmazhar.continuum.ui.theme.ContinuumTheme
import io.github.sharjeelmazhar.continuum.update.Updater

class MainActivity : ComponentActivity() {
    /** A `continuum://pair` link opened from outside the app, waiting for the user to confirm. */
    private val externalLink = mutableStateOf<String?>(null)

    /** Bumped on every resume so the UI re-checks settings the user may have changed. */
    private val resumeTick = mutableIntStateOf(0)

    /** Set by the Banking mode tile before it's set up: open Settings, where it's explained. */
    private val showSettings = mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        handleIntent(intent)
        PairedStore(this).load()?.let { pc ->
            if (Link.state.value is LinkState.Unpaired) Link.mutableStateForUi(LinkState.Connecting(pc.name))
            ContinuumService.start(this)
        }
        setContent { ContinuumTheme { App(externalLink, resumeTick.intValue, showSettings) } }
    }

    override fun onStart() {
        super.onStart()
        Presence.ui(true)
    }

    override fun onStop() {
        Presence.ui(false)
        super.onStop()
    }

    override fun onResume() {
        super.onResume()
        io.github.sharjeelmazhar.continuum.dev.BankingMode.heal(this)
        resumeTick.intValue++
        // Also covers phones that aren't paired yet (the background service only runs when paired).
        Thread { Updater.check(applicationContext, maxAgeMs = Updater.ON_OPEN_MS) }.start()
        // Opening the app retries at once (e.g. after granting a permission in Settings).
        if (PairedStore(this).load() != null) ContinuumService.start(this)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleIntent(intent)
    }

    private fun handleIntent(intent: Intent?) {
        if (intent?.getStringExtra(EXTRA_SHOW) == SHOW_BANKING) showSettings.value = true
        val data = intent?.data ?: return
        if (intent.action != Intent.ACTION_VIEW || data.scheme != "continuum") return
        // Android hands the original link back when it recreates the task (from Recents, after
        // an update). Each link has a one-time secret, so a link seen before is never asked again.
        val link = data.toString()
        val prefs = getSharedPreferences("ui", MODE_PRIVATE)
        val digest = Crypto.hex(java.security.MessageDigest.getInstance("SHA-256").digest(link.toByteArray()))
        if (prefs.getString("last_pair_link", null) == digest) return
        prefs.edit().putString("last_pair_link", digest).apply()
        externalLink.value = link
    }

    companion object {
        const val EXTRA_SHOW = "show"
        const val SHOW_BANKING = "banking"
    }
}
