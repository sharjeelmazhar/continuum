package io.github.sharjeelmazhar.continuum.dev

import org.junit.Assert.assertEquals
import org.junit.Test

class BankingModeTest {
    private val pkg = "io.example.app"
    private val watcher = "io.example.app.clip.CopyWatcher"
    private val remote = "io.example.app.mirror.RemoteControl"

    @Test fun nothingMissingWhenOnInEitherForm() {
        val enabled = setOf("$pkg/$watcher", "$pkg/.mirror.RemoteControl", "other.app/.Svc")
        assertEquals(emptySet<String>(), BankingMode.missing(pkg, setOf(watcher, remote), enabled))
    }

    @Test fun missingHelperIsAddedInLongForm() {
        assertEquals(setOf("$pkg/$remote"), BankingMode.missing(pkg, setOf(watcher, remote), setOf("$pkg/$watcher")))
    }

    @Test fun anotherAppWithTheSameClassDoesNotCount() {
        assertEquals(setOf("$pkg/$watcher"), BankingMode.missing(pkg, setOf(watcher), setOf("other.app/$watcher")))
    }

    @Test fun nothingWantedNothingAdded() {
        assertEquals(emptySet<String>(), BankingMode.missing(pkg, emptySet(), emptySet()))
    }

    @Test fun oursReadsBothFormsAndSkipsOtherApps() {
        val enabled = setOf("$pkg/$watcher", "$pkg/.mirror.RemoteControl", "other.app/.Svc", "garbage")
        assertEquals(setOf(watcher, remote), BankingMode.ours(pkg, enabled))
    }
}
