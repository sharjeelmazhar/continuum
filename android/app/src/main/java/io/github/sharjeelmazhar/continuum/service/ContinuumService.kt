package io.github.sharjeelmazhar.continuum.service

import android.content.ClipData
import android.net.Uri
import androidx.core.content.IntentCompat
import io.github.sharjeelmazhar.continuum.proto.ShareAccept
import io.github.sharjeelmazhar.continuum.proto.ShareOffer
import io.github.sharjeelmazhar.continuum.proto.ShareReject
import io.github.sharjeelmazhar.continuum.proto.ShareResult
import io.github.sharjeelmazhar.continuum.share.FileSender
import io.github.sharjeelmazhar.continuum.share.Outgoing
import io.github.sharjeelmazhar.continuum.share.Shortcuts
import io.github.sharjeelmazhar.continuum.share.ClipSync
import io.github.sharjeelmazhar.continuum.share.ScreenshotWatcher
import io.github.sharjeelmazhar.continuum.feature.Features
import io.github.sharjeelmazhar.continuum.update.Updater
import io.github.sharjeelmazhar.continuum.share.FileReceiver
import io.github.sharjeelmazhar.continuum.share.Received
import io.github.sharjeelmazhar.continuum.clip.SendClipboardActivity
import io.github.sharjeelmazhar.continuum.proto.ClipAssembler
import io.github.sharjeelmazhar.continuum.proto.ClipContent
import io.github.sharjeelmazhar.continuum.proto.Clip
import io.github.sharjeelmazhar.continuum.proto.ClipboardPart
import android.content.ClipboardManager
import android.text.format.Formatter
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withTimeout
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonPrimitive
import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.os.BatteryManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import io.github.sharjeelmazhar.continuum.MainActivity
import io.github.sharjeelmazhar.continuum.R
import io.github.sharjeelmazhar.continuum.data.PairedComputer
import io.github.sharjeelmazhar.continuum.data.PairedStore
import io.github.sharjeelmazhar.continuum.net.Discovery
import io.github.sharjeelmazhar.continuum.net.Identity
import io.github.sharjeelmazhar.continuum.net.Session
import io.github.sharjeelmazhar.continuum.net.Tls
import io.github.sharjeelmazhar.continuum.net.UnsupportedAndroidException
import io.github.sharjeelmazhar.continuum.net.WrongComputerException
import io.github.sharjeelmazhar.continuum.feature.NotifBridge
import io.github.sharjeelmazhar.continuum.proto.BatteryStatus
import io.github.sharjeelmazhar.continuum.proto.Crypto
import io.github.sharjeelmazhar.continuum.proto.Envelope
import io.github.sharjeelmazhar.continuum.proto.Hello
import io.github.sharjeelmazhar.continuum.proto.MessageType
import io.github.sharjeelmazhar.continuum.proto.PairAccept
import io.github.sharjeelmazhar.continuum.proto.PairReject
import io.github.sharjeelmazhar.continuum.proto.PairRequest
import io.github.sharjeelmazhar.continuum.proto.PairUri
import io.github.sharjeelmazhar.continuum.proto.Presence as PresenceBody
import io.github.sharjeelmazhar.continuum.proto.Protocol
import io.github.sharjeelmazhar.continuum.ui.LOCAL_NETWORK
import java.io.IOException
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Foreground service that owns the connection to the paired computer: pairs, connects,
 * reconnects with backoff, keeps the link alive and reports the battery (docs/PROTOCOL.md).
 */
class ContinuumService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val wake = Channel<Unit>(Channel.CONFLATED)
    private lateinit var store: PairedStore
    private var loop: Job? = null
    @Volatile private var session: Session? = null
    @Volatile private var lastBattery: BatteryStatus? = null
    @Volatile private var sentBattery: BatteryStatus? = null
    @Volatile private var sentBatteryAt = 0L
    /** Look the computer up on the LAN on the next failed attempt (network changed, app opened, …). */
    @Volatile private var discoverNext = true
    @Volatile private var wakeSocket: DatagramSocket? = null
    @Volatile private var computer: PairedComputer? = null

    /** Files waiting to be sent, in order. Survives reconnects (not process death). */
    private val outgoing = Channel<Outgoing>(Channel.UNLIMITED)
    private val offerReplies = ConcurrentHashMap<String, CompletableDeferred<Envelope>>()
    private val shareResults = ConcurrentHashMap<String, CompletableDeferred<ShareResult>>()
    /** Incoming transfers in progress, so a repeated offer doesn't start a second copy. */
    private val receiving = ConcurrentHashMap.newKeySet<String>()
    private val queued = ConcurrentHashMap.newKeySet<String>()
    private lateinit var receiver: FileReceiver
    @Volatile private var peerCaps: List<String> = emptyList()

    private class PairRejected(reason: String) : Exception(reason)
    private class UnpairedByComputer : Exception()

    override fun onBind(intent: Intent?): IBinder? = null

    /** Debugging switched back on by hand ends banking mode: bring the paused helpers back. */
    private val debugObserver = object : android.database.ContentObserver(android.os.Handler(android.os.Looper.getMainLooper())) {
        override fun onChange(selfChange: Boolean) = io.github.sharjeelmazhar.continuum.dev.BankingMode.heal(this@ContinuumService)
    }

    override fun onCreate() {
        super.onCreate()
        store = PairedStore(this)
        io.github.sharjeelmazhar.continuum.dev.BankingMode.heal(this)
        for (key in listOf(Settings.Global.ADB_ENABLED, Settings.Global.DEVELOPMENT_SETTINGS_ENABLED)) {
            contentResolver.registerContentObserver(Settings.Global.getUriFor(key), false, debugObserver)
        }
        NotifBridge.rebindIfNeeded(this)
        val nm = getSystemService(NotificationManager::class.java)
        Channels.ensure(this)
        val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE else 0
        ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(Link.state.value), type)
        scope.launch { Link.state.collect { nm.notify(NOTIFICATION_ID, notification(it)) } }
        ContextCompat.registerReceiver(this, batteryReceiver, IntentFilter(Intent.ACTION_BATTERY_CHANGED), ContextCompat.RECEIVER_NOT_EXPORTED)
        Presence.screen(getSystemService(PowerManager::class.java)?.isInteractive ?: true)
        val screenEvents = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_USER_PRESENT)
        }
        ContextCompat.registerReceiver(this, screenReceiver, screenEvents, ContextCompat.RECEIVER_NOT_EXPORTED)
        getSystemService(ConnectivityManager::class.java).registerDefaultNetworkCallback(networkCallback)
        scope.launch { listenForWake() }
        scope.launch {
            for (job in outgoing) {
                try {
                    send(job)
                } finally {
                    queued.remove(job.transferId)
                }
            }
        }
        receiver = FileReceiver(this)
        scope.launch {
            receiver.cleanOld()
            Updater.cleanDownloads(this@ContinuumService)
        }
        scope.launch { checkForUpdates() }
        scope.launch { for (c in ClipSync.outgoing) sendClipboard(c) }
        screenshots = ScreenshotWatcher(this)
        getSharedPreferences(StatusPrefs.FILE, MODE_PRIVATE).registerOnSharedPreferenceChangeListener(prefsListener)
        // Android 9 and older let background apps read the clipboard, so copies go out by
        // themselves. Newer versions only report our own changes here (and reading would show a
        // "pasted" notice), so there "Send clipboard" does it.
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            getSystemService(ClipboardManager::class.java).addPrimaryClipChangedListener(clipListener)
        }
    }

    /** The screenshot switch: watch the gallery only while it's on and we're connected. */
    private val prefsListener = android.content.SharedPreferences.OnSharedPreferenceChangeListener { _, _ ->
        screenshots?.update(session != null)
    }

    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener {
        scope.launch { ClipSync.read(this@ContinuumService)?.let { ClipSync.send(it) } }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_PAIR -> PairUri.parse(intent.getStringExtra(EXTRA_URI).orEmpty())?.let { restart(it) }
            ACTION_UNPAIR -> unpair()
            ACTION_REFRESH_STATUS -> {
                val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE else 0
                ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(Link.state.value), type)
                if (loop?.isActive != true) restart(null)
            }
            ACTION_MIRROR -> {
                scope.launch { requestMirror() }
                if (loop?.isActive != true) restart(null) else wake.trySend(Unit)
            }
            ACTION_SEND -> {
                val uris = IntentCompat.getParcelableArrayListExtra(intent, EXTRA_URIS, Uri::class.java).orEmpty()
                scope.launch { queueFiles(uris) }
                if (loop?.isActive != true) restart(null) else wake.trySend(Unit)
            }
            // A plain start (app opened, boot) also means "try now" if we're waiting.
            else -> if (loop?.isActive != true) restart(null) else {
                discoverNext = true
                wake.trySend(Unit)
            }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        contentResolver.unregisterContentObserver(debugObserver)
        unregisterReceiver(batteryReceiver)
        unregisterReceiver(screenReceiver)
        getSharedPreferences(StatusPrefs.FILE, MODE_PRIVATE).unregisterOnSharedPreferenceChangeListener(prefsListener)
        screenshots?.stop()
        getSystemService(ClipboardManager::class.java).removePrimaryClipChangedListener(clipListener)
        runCatching { getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(networkCallback) }
        session?.close()
        wakeSocket?.close()
        scope.cancel()
        super.onDestroy()
    }

    private fun restart(pairUri: PairUri?) {
        val old = loop
        session?.close()
        loop = scope.launch {
            old?.cancel()
            old?.join()
            run(pairUri)
        }
    }

    private fun unpair() {
        val s = session
        scope.launch {
            runCatching { s?.send(Envelope(MessageType.UNPAIR)) }
            s?.close()
            loop?.cancel()
            store.clear()
            Shortcuts.remove(this@ContinuumService)
            Link.mutableState.value = LinkState.Unpaired()
            stopSelf()
        }
    }

    private suspend fun run(initialPairUri: PairUri?) {
        var pairUri = initialPairUri
        var backoffMs = 1_000L
        var failures = 0
        while (scope.isActive) {
            val pc = store.load()
            if (pairUri == null && pc == null) {
                if (Link.state.value !is LinkState.Unpaired) Link.mutableState.value = LinkState.Unpaired()
                stopSelf()
                return
            }
            try {
                if (pairUri != null) {
                    val uri = pairUri
                    pairUri = null
                    Link.mutableState.value = LinkState.Pairing(uri.name.ifEmpty { "your computer" })
                    val session = Session(connectAny(uri.hosts, uri.port, uri.fingerprint))
                    val paired = try {
                        pair(session, uri)
                    } catch (e: Exception) {
                        session.close()
                        throw e
                    }
                    backoffMs = 1_000
                    runSession(session, paired, justPaired = true)
                } else if (pc != null) {
                    if (!hasLocalNetworkPermission()) {
                        // Opening the app (or granting in Settings and coming back) wakes us.
                        Link.mutableState.value = LinkState.Offline(pc.name, getString(R.string.local_network_missing))
                        wake.receive()
                        continue
                    }
                    if (!hasNetwork()) {
                        // No network at all: don't burn battery retrying; the network callback wakes us.
                        Link.mutableState.value = LinkState.Offline(pc.name, getString(R.string.no_network))
                        wake.receive()
                        continue
                    }
                    Link.mutableState.value = LinkState.Connecting(pc.name)
                    val discover = discoverNext || failures % DISCOVER_EVERY == 0
                    discoverNext = false
                    val socket = try {
                        connectKnownOrDiscovered(pc, discover)
                    } catch (e: Exception) {
                        failures++
                        throw e
                    }
                    failures = 0
                    backoffMs = 1_000
                    runSession(Session(socket), pc, justPaired = false)
                }
            } catch (e: PairRejected) {
                setFailure(pc, e.message ?: "The computer refused the pairing.")
            } catch (_: UnpairedByComputer) {
                Log.i(TAG, "computer removed the pairing")
                store.clear()
                Shortcuts.remove(this)
                Link.mutableState.value = LinkState.Unpaired("The computer removed this phone. Scan a new code to pair again.")
                continue
            } catch (e: UnsupportedAndroidException) {
                setFailure(pc, "Continuum needs Android 10 or newer for now.")
                if (pc != null) return
            } catch (e: Exception) {
                if (e is kotlinx.coroutines.CancellationException) throw e
                Log.i(TAG, "connection failed: $e")
                val name = pc?.name ?: "your computer"
                val reason = if (causedByWrongComputer(e)) {
                    "$name has a different security key now. Remove it here and pair again."
                } else {
                    "Can't reach $name. Make sure Continuum is open on it and both devices are on the same Wi-Fi."
                }
                setFailure(pc, reason)
            }
            withTimeoutOrNull(backoffMs) { wake.receive() }
            // With the screen off nobody is waiting: try rarely. Screen on, the app, the
            // network and the computer's wake nudge all retry at once anyway.
            backoffMs = (backoffMs * 2).coerceAtMost(if (Presence.screenOn) MAX_BACKOFF_MS else MAX_BACKOFF_SCREEN_OFF_MS)
        }
    }

    private fun setFailure(pc: PairedComputer?, reason: String) {
        Link.mutableState.value = if (pc == null) LinkState.Unpaired(reason) else LinkState.Offline(pc.name, reason)
    }

    private fun causedByWrongComputer(e: Throwable): Boolean =
        generateSequence(e) { it.cause }.take(8).any { it is WrongComputerException }

    private fun connectAny(hosts: List<String>, port: Int, fingerprint: ByteArray): javax.net.ssl.SSLSocket {
        var last: Exception = IOException("no address")
        for (host in hosts) {
            try {
                return Tls.connect(host, port, Identity.get(), fingerprint)
            } catch (e: Exception) {
                if (causedByWrongComputer(e) || e is UnsupportedAndroidException) throw e
                last = e
            }
        }
        throw last
    }

    /** Tries the saved addresses; if they fail, looks the computer up by id on the LAN (its IP may have changed). */
    private suspend fun connectKnownOrDiscovered(pc: PairedComputer, discover: Boolean): javax.net.ssl.SSLSocket {
        val fp = Crypto.unhex(pc.fingerprint)!!
        return try {
            connectAny(pc.hosts, pc.port, fp)
        } catch (e: Exception) {
            if (causedByWrongComputer(e) || e is UnsupportedAndroidException || !discover) throw e
            val (host, port) = Discovery.find(this, pc.id) ?: throw e
            if (host in pc.hosts && port == pc.port) throw e
            Log.i(TAG, "${pc.name} found at a new address")
            connectAny(listOf(host), port, fp).also {
                // Saved only after the pinned TLS handshake proved it's our computer.
                store.save(pc.copy(hosts = listOf(host), port = port))
            }
        }
    }

    private fun hasLocalNetworkPermission(): Boolean = Build.VERSION.SDK_INT < 37 ||
        ContextCompat.checkSelfPermission(this, LOCAL_NETWORK) == PackageManager.PERMISSION_GRANTED

    private fun hasNetwork(): Boolean = getSystemService(ConnectivityManager::class.java).activeNetwork != null

    private fun pair(session: Session, uri: PairUri): PairedComputer {
        val me = Identity.get()
        val request = PairRequest(deviceName(), deviceType(), Crypto.pairingProof(uri.secret, uri.fingerprint, me.fingerprint))
        session.send(Envelope.of(MessageType.PAIR_REQUEST, PairRequest.serializer(), request))
        val reply = session.receive()
        when (reply.type) {
            MessageType.PAIR_ACCEPT -> {
                val accept = reply.body(PairAccept.serializer())
                if (accept.id != Crypto.deviceId(uri.fingerprint)) throw IOException("computer id mismatch")
                val pc = PairedComputer(accept.id, accept.name, accept.deviceType, Crypto.hex(uri.fingerprint), uri.hosts, uri.port)
                store.save(pc)
                Log.i(TAG, "paired with ${pc.name}")
                return pc
            }
            MessageType.PAIR_REJECT -> throw PairRejected(reply.body(PairReject.serializer()).reason)
            else -> throw IOException("unexpected reply ${reply.type}")
        }
    }

    private suspend fun runSession(session: Session, pc: PairedComputer, justPaired: Boolean) {
        val me = Identity.get()
        try {
            session.send(Envelope.of(MessageType.HELLO, Hello.serializer(), Hello(Protocol.VERSION, me.deviceId, deviceName(), deviceType(), Protocol.CAPS, "${Build.MANUFACTURER} ${Build.MODEL}".trim().take(64))))
            val reply = session.receive()
            // The computer answers hello with pair.reject when it no longer knows this phone.
            if (reply.type == MessageType.PAIR_REJECT && !justPaired) throw UnpairedByComputer()
            if (reply.type != MessageType.HELLO) throw IOException("expected hello, got ${reply.type}")
            peerCaps = reply.body(Hello.serializer()).caps
            session.socket.soTimeout = Protocol.IDLE_TIMEOUT_MS
            this.session = session
            NotifBridge.rebindIfNeeded(this)
            computer = pc
            Shortcuts.publish(this, pc)
            sentBattery = null
            Link.mutableState.value = LinkState.Connected(pc.name)
            Log.i(TAG, "connected to ${pc.name}")
            sendBatteryIfChanged()
            screenshots?.update(true)
            val presence = Protocol.CAP_PRESENCE in peerCaps
            // Our own ping only when the line has been quiet (the computer pings us).
            val quietMs = if (presence) Protocol.PING_IDLE_SLOW_MS else Protocol.PING_INTERVAL_MS
            val pinger = scope.launch {
                while (isActive) {
                    val sinceMs = (System.nanoTime() - session.lastReceived) / 1_000_000
                    if (sinceMs < quietMs) {
                        delay(quietMs - sinceMs)
                        continue
                    }
                    runCatching { session.send(Envelope(MessageType.PING)) }.onFailure { session.close() }
                    delay(quietMs)
                }
            }
            // Tells the computer when nobody uses the phone, so it pings rarely then.
            val presenceJob = if (presence) {
                scope.launch {
                    Presence.active.collect { active ->
                        runCatching { session.send(Envelope.of(MessageType.PRESENCE, PresenceBody.serializer(), PresenceBody(active))) }
                    }
                }
            } else {
                null
            }
            val clip = ClipAssembler()
            val host = session.socket.inetAddress.hostAddress!!
            val port = session.socket.port
            val mirrorLink = io.github.sharjeelmazhar.continuum.mirror.Mirror.Link(
                pc.name,
                { env -> session.send(env) },
                { Tls.connect(host, port, Identity.get(), Crypto.unhex(pc.fingerprint)!!) },
                viewer = Protocol.CAP_MIRROR_VIEW in peerCaps,
            )
            val features = Features(this, scope, session, peerCaps, pc.name, { uris -> queueFiles(uris) }, mirrorLink) { out, token, from ->
                sendDownload(session, pc, out, token, from)
            }
            features.start()
            try {
                while (true) {
                    val msg = session.receive()
                    when (msg.type) {
                        MessageType.UNPAIR -> throw UnpairedByComputer()
                        MessageType.PING -> session.sendPong()
                        MessageType.SHARE_ACCEPT, MessageType.SHARE_REJECT ->
                            msg.body["transfer_id"]?.jsonPrimitive?.contentOrNull?.let { offerReplies.remove(it)?.complete(msg) }
                        MessageType.SHARE_RESULT -> {
                            val r = msg.body(ShareResult.serializer())
                            shareResults.remove(r.transferId)?.complete(r)
                        }
                        MessageType.SHARE_OFFER -> {
                            val offer = msg.body(ShareOffer.serializer())
                            if (receiving.add(offer.transferId)) {
                                scope.launch {
                                    try {
                                        receive(session, pc, offer)
                                    } finally {
                                        receiving.remove(offer.transferId)
                                    }
                                }
                            }
                        }
                        MessageType.CLIPBOARD -> runCatching { msg.body(ClipboardPart.serializer()) }.getOrNull()
                            ?.let { clip.push(it) }
                            ?.let { ClipSync.apply(this, it) }
                        else -> features.handle(msg)
                    }
                }
            } finally {
                features.stop()
                pinger.cancel()
                presenceJob?.cancel()
            }
        } finally {
            this.session = null
            session.close()
            screenshots?.update(false)
        }
    }

    /** Queues files to send; false if none could be read. Sharing files still going is a no-op. */
    private suspend fun queueFiles(uris: List<Uri>): Boolean {
        val job = Outgoing.resolve(this, uris) ?: return false
        if (queued.add(job.transferId)) outgoing.send(job)
        return true
    }

    /** Sends one queued transfer, waiting for a connection and resuming after drops (up to 5 tries). */
    private suspend fun send(job: Outgoing) {
        val nm = getSystemService(NotificationManager::class.java)
        val notifId = job.transferId.hashCode()
        while (true) {
            Link.state.first { it is LinkState.Connected }
            val s = session
            val pc = computer
            if (s == null || pc == null) {
                delay(200)
                continue
            }
            job.attempts++
            val failure = try {
                val accept = CompletableDeferred<Envelope>().also { offerReplies[job.transferId] = it }
                val result = CompletableDeferred<ShareResult>().also { shareResults[job.transferId] = it }
                s.send(Envelope.of(MessageType.SHARE_OFFER, ShareOffer.serializer(), ShareOffer(job.transferId, job.files)))
                val reply = withTimeout(15_000) { accept.await() }
                if (reply.type == MessageType.SHARE_REJECT) {
                    notifyDone(nm, notifId, getString(R.string.send_failed, pc.name), reply.body(ShareReject.serializer()).reason, TransferEvent.Failed)
                    return
                }
                val ok = reply.body(ShareAccept.serializer())
                val title = if (job.files.size == 1) getString(R.string.sending_one, job.files[0].name, pc.name)
                else resources.getQuantityString(R.plurals.sending_many, job.files.size, job.files.size, pc.name)
                val poster = ProgressPoster(notifId, title, job.totalBytes, ok.offsets.sum(), upload = true)
                try {
                    TransferLocks.held(this) {
                        FileSender.stream(this, s.socket.inetAddress.hostAddress!!, s.socket.port, Crypto.unhex(pc.fingerprint)!!, job, ok.token, ok.offsets, poster::update)
                    }
                } finally {
                    poster.stop()
                }
                val r = withTimeout(120_000) { result.await() }
                if (r.ok) {
                    Shortcuts.reportUsed(this, pc.id)
                    val title = if (job.files.size == 1) getString(R.string.sent_one, job.files[0].name) else resources.getQuantityString(R.plurals.sent_many, job.files.size, job.files.size)
                    notifyDone(nm, notifId, title, getString(R.string.sent_to, pc.name), TransferEvent.Sent)
                    return
                }
                r.error ?: "unknown error"
            } catch (e: Exception) {
                if (e is kotlinx.coroutines.CancellationException && !scope.isActive) throw e
                Log.i(TAG, "transfer attempt ${job.attempts} failed: $e")
                e.message ?: e.toString()
            } finally {
                offerReplies.remove(job.transferId)
                shareResults.remove(job.transferId)
            }
            if (job.attempts >= 5) {
                notifyDone(nm, notifId, getString(R.string.send_failed, pc.name), failure, TransferEvent.Failed)
                return
            }
            nm.notify(notifId, waitingNotification(pc.name, job))
            delay(2_000L * job.attempts)
        }
    }

    /** A file the computer is downloading from this phone, streamed raw with a progress notification. */
    private suspend fun sendDownload(s: Session, pc: PairedComputer, out: io.github.sharjeelmazhar.continuum.feature.Outgoing, token: String, from: Long) {
        val nm = getSystemService(NotificationManager::class.java)
        val notifId = token.hashCode()
        val title = getString(R.string.sending_one, out.name, pc.name)
        val poster = ProgressPoster(notifId, title, out.size, from, upload = true)
        try {
            withContext(Dispatchers.IO) {
                TransferLocks.held(this@ContinuumService) {
                    FileSender.streamRaw(s.socket.inetAddress.hostAddress!!, s.socket.port, Crypto.unhex(pc.fingerprint)!!, token, out.input, out.size, from, poster::update)
                }
            }
        } finally {
            poster.stop()
            nm.cancel(notifId)
        }
    }

    /**
     * Keeps a transfer's progress notification up to date twice a second from the bytes the
     * transfer reports: the speed of the last few seconds (it drops to nothing when the transfer
     * stalls, even with no callbacks), and the notification comes back if the user swipes it
     * away (Android 14+ lets them) while the transfer runs. [stop] before posting the result.
     */
    private inner class ProgressPoster(private val notifId: Int, private val title: String, total: Long, start: Long, private val upload: Boolean) {
        private val meter = SpeedMeter(total, start)
        private val done = AtomicLong(start)
        private val nm = getSystemService(NotificationManager::class.java)
        private val job = scope.launch {
            while (isActive) {
                nm.notify(notifId, progressNotification(title, meter, done.get(), upload))
                delay(500)
            }
        }

        fun update(bytes: Long) = done.set(bytes)

        suspend fun stop() = job.cancelAndJoin()
    }

    /** "35 MB of 120 MB · 11 MB/s · 8 s left" with a real progress bar. */
    private fun progressNotification(title: String, meter: SpeedMeter, done: Long, upload: Boolean): Notification {
        val pct = if (meter.total > 0) (done.coerceIn(0, meter.total) * 1000.0 / meter.total).toInt() else 0
        val speed = meter.bytesPerSecond(done)
        var text = getString(R.string.progress_of, Formatter.formatShortFileSize(this, done), Formatter.formatShortFileSize(this, meter.total))
        if (meter.total > 0 && done >= meter.total) {
            text += " · " + getString(R.string.finishing)
        } else if (speed > 0) {
            text += " · " + getString(R.string.per_second, Formatter.formatShortFileSize(this, speed))
            val left = (meter.total - done + speed - 1) / speed
            if (left < 100 * 3600) text += " · " + timeLeft(left)
        }
        return NotificationCompat.Builder(this, Channels.forTransfer(TransferEvent.Progress))
            .setSmallIcon(if (upload) android.R.drawable.stat_sys_upload else android.R.drawable.stat_sys_download)
            .setContentTitle(title)
            .setContentText(text)
            .setProgress(1000, pct, false)
            .setOngoing(true)
            .setSilent(true)
            .setOnlyAlertOnce(true)
            .build()
    }

    private fun timeLeft(secs: Long): String = when {
        secs < 60 -> getString(R.string.left_seconds, secs)
        secs < 3600 -> getString(R.string.left_minutes, secs / 60, secs % 60)
        else -> getString(R.string.left_hours, secs / 3600, secs / 60 % 60)
    }

    private fun waitingNotification(computer: String, job: Outgoing): Notification {
        val title = if (job.files.size == 1) getString(R.string.sending_one, job.files[0].name, computer)
        else resources.getQuantityString(R.plurals.sending_many, job.files.size, job.files.size, computer)
        return NotificationCompat.Builder(this, Channels.forTransfer(TransferEvent.Waiting))
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle(title)
            .setContentText(getString(R.string.waiting_for, computer))
            .setProgress(0, 0, true)
            .setOngoing(true)
            .setSilent(true)
            .build()
    }

    /** Receives files the computer offers (docs/PROTOCOL.md, "File transfer"). */
    private suspend fun receive(s: Session, pc: PairedComputer, offer: ShareOffer) {
        val nm = getSystemService(NotificationManager::class.java)
        val notifId = offer.transferId.hashCode()
        val offsets = receiver.prepare(offer).getOrElse { e ->
            runCatching {
                s.send(Envelope.of(MessageType.SHARE_REJECT, ShareReject.serializer(), ShareReject(offer.transferId, e.message ?: "refused")))
            }
            notifyDone(nm, notifId, getString(R.string.receive_failed, pc.name), e.message.orEmpty(), TransferEvent.Failed, download = true)
            return
        }
        val token = Crypto.hex(ByteArray(16).also { java.security.SecureRandom().nextBytes(it) })
        s.send(Envelope.of(MessageType.SHARE_ACCEPT, ShareAccept.serializer(), ShareAccept(offer.transferId, token, offsets)))
        val total = offer.files.sumOf { it.size }
        val title = if (offer.files.size == 1) getString(R.string.receiving_one, offer.files[0].name, pc.name)
        else resources.getQuantityString(R.plurals.receiving_many, offer.files.size, offer.files.size, pc.name)
        val poster = ProgressPoster(notifId, title, total, offsets.sum(), upload = false)
        val result = try {
            runCatching {
                if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) throw IOException("needs Android 10")
                TransferLocks.held(this) {
                    receiver.receive(s.socket.inetAddress.hostAddress!!, s.socket.port, Crypto.unhex(pc.fingerprint)!!, offer, token, offsets, poster::update)
                }
            }
        } finally {
            poster.stop()
        }
        val report = result.fold(
            { saved -> ShareResult(offer.transferId, true, saved.map { it.name }) },
            { e -> ShareResult(offer.transferId, false, error = e.message ?: e.toString()) },
        )
        runCatching { s.send(Envelope.of(MessageType.SHARE_RESULT, ShareResult.serializer(), report)) }
        result.onSuccess { saved -> notifyReceived(nm, notifId, pc.name, saved) }
            .onFailure { e ->
                Log.i(TAG, "receiving failed: $e")
                // The computer retries (and we resume) unless it gives up; show it as waiting.
                nm.cancel(notifId)
            }
    }

    private fun notifyReceived(nm: NotificationManager, id: Int, computer: String, saved: List<Received>) {
        val open = if (saved.size == 1) {
            Intent(Intent.ACTION_VIEW).setDataAndType(saved[0].uri, saved[0].mime).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        } else {
            Intent(android.app.DownloadManager.ACTION_VIEW_DOWNLOADS)
        }.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        val pi = PendingIntent.getActivity(this, id, open, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val title = if (saved.size == 1) getString(R.string.received_one, saved[0].name)
        else resources.getQuantityString(R.plurals.received_many, saved.size, saved.size)
        nm.notify(
            id,
            NotificationCompat.Builder(this, Channels.forTransfer(TransferEvent.Received))
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setContentTitle(title)
                .setContentText(getString(R.string.received_from, computer))
                .setContentIntent(pi)
                .setAutoCancel(true)
                .build(),
        )
    }

    /** Looks for a new release on GitHub now and then; tells the user once per version. */
    private suspend fun checkForUpdates() {
        val prefs = getSharedPreferences("update", MODE_PRIVATE)
        while (scope.isActive) {
            if (hasNetwork()) {
                Updater.check(this)?.let { release ->
                    if (prefs.getString("notified", null) != release.version) {
                        prefs.edit().putString("notified", release.version).apply()
                        val open = PendingIntent.getActivity(this, 3, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
                        getSystemService(NotificationManager::class.java).notify(
                            UPDATE_NOTIFICATION_ID,
                            NotificationCompat.Builder(this, Channels.UPDATES)
                                .setSmallIcon(R.drawable.ic_stat_continuum)
                                .setContentTitle(getString(R.string.update_title, release.version))
                                .setContentText(getString(R.string.update_tap))
                                .setContentIntent(open)
                                .setAutoCancel(true)
                                .build(),
                        )
                    }
                }
            }
            // Sleep until the next check is due (Updater checks at most every 12 hours).
            delay(Updater.untilNextCheck(this))
        }
    }

    /** Sends a copied text or image to the computer, unless it just came from there. */
    /** Asks the computer to open its mirror window for this phone (Mirror tile). */
    private suspend fun requestMirror() {
        val s = session ?: withTimeoutOrNull(10_000) {
            Link.state.first { it is LinkState.Connected }
            session
        }
        // Only computers that announce mirror.view (0.5.9+) understand the request.
        val sent = s != null && Protocol.CAP_MIRROR_VIEW in peerCaps &&
            runCatching { s.send(Envelope(io.github.sharjeelmazhar.continuum.proto.FeatureType.MIRROR_REQUEST)) }.isSuccess
        if (!sent) {
            android.os.Handler(mainLooper).post {
                android.widget.Toast.makeText(this, R.string.mirror_tile_offline, android.widget.Toast.LENGTH_LONG).show()
            }
        }
    }

    private suspend fun sendClipboard(c: ClipContent) {
        if (c.digest == ClipSync.lastDigest) return
        val s = session ?: withTimeoutOrNull(15_000) {
            Link.state.first { it is LinkState.Connected }
            session
        } ?: return
        if (Protocol.CAP_CLIPBOARD !in peerCaps) return
        val parts = Clip.split(c) ?: return
        ClipSync.lastDigest = c.digest
        runCatching { parts.forEach { s.send(Envelope.of(MessageType.CLIPBOARD, ClipboardPart.serializer(), it)) } }
            .onFailure { Log.i(TAG, "clipboard not sent: $it") }
    }

    private fun notifyDone(nm: NotificationManager, id: Int, title: String, text: String, event: TransferEvent, download: Boolean = false) {
        nm.notify(
            id,
            NotificationCompat.Builder(this, Channels.forTransfer(event))
                .setSmallIcon(if (download) android.R.drawable.stat_sys_download_done else android.R.drawable.stat_sys_upload_done)
                .setContentTitle(title)
                .setContentText(text)
                .setAutoCancel(true)
                .build(),
        )
    }

    private fun sendBatteryIfChanged() {
        val battery = lastBattery ?: return
        val s = session ?: return
        if (battery == sentBattery) return
        val now = SystemClock.elapsedRealtime()
        if (!Charging.worthSending(sentBattery, battery, now - sentBatteryAt)) return
        sentBattery = battery
        sentBatteryAt = now
        scope.launch {
            runCatching { s.send(Envelope.of(MessageType.BATTERY_STATUS, BatteryStatus.serializer(), battery)) }
                .onFailure { if (sentBattery === battery) sentBattery = null }
        }
    }

    /**
     * Listens for the computer's "I'm back" nudge (desktop `wake.rs`) so we reconnect at once
     * instead of at the next retry. Only a nudge from our paired computer's id counts, and it
     * only triggers a normal (pinned) connection attempt.
     */
    private fun listenForWake() {
        val socket = runCatching {
            DatagramSocket(null).apply {
                reuseAddress = true
                bind(InetSocketAddress(Protocol.DEFAULT_PORT))
            }
        }.getOrElse {
            Log.i(TAG, "wake listener unavailable: $it")
            return
        }
        wakeSocket = socket
        val buf = ByteArray(128)
        socket.use {
            while (scope.isActive) {
                val packet = DatagramPacket(buf, buf.size)
                runCatching { it.receive(packet) }.onFailure { return }
                val text = String(packet.data, 0, packet.length, Charsets.UTF_8)
                val id = store.load()?.id ?: continue
                if (text == "$WAKE_PREFIX$id" && session == null) {
                    // The computer just started: its address may have changed too.
                    discoverNext = true
                    wake.trySend(Unit)
                }
            }
        }
    }

    private val chargeClock = ChargeClock()
    private var screenshots: ScreenshotWatcher? = null

    private val batteryReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
            val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, 100)
            if (level < 0 || scale <= 0) return
            val status = intent.getIntExtra(BatteryManager.EXTRA_STATUS, -1)
            val charging = status == BatteryManager.BATTERY_STATUS_CHARGING || status == BatteryManager.BATTERY_STATUS_FULL
            val percent = (level * 100 / scale).coerceIn(0, 100)
            lastBattery = if (charging) {
                val bm = context.getSystemService(BatteryManager::class.java)
                val watts = Charging.watts(
                    bm?.getIntProperty(BatteryManager.BATTERY_PROPERTY_CURRENT_NOW) ?: 0,
                    intent.getIntExtra(BatteryManager.EXTRA_VOLTAGE, 0),
                )
                // Hidden extras SystemUI uses for "Charging rapidly"; missing on some phones.
                val charger = Charging.chargerWatts(
                    intent.getIntExtra("max_charging_current", 0),
                    intent.getIntExtra("max_charging_voltage", 0),
                )
                val fromAndroid = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                    bm?.computeChargeTimeRemaining()?.takeIf { it > 0 }?.let { (it / 60_000).toInt() }
                } else {
                    null
                }
                val estimate = chargeClock.update(percent, true, SystemClock.elapsedRealtime())
                BatteryStatus(
                    percent,
                    true,
                    watts = Charging.roundWatts(watts),
                    fast = Charging.fast(watts, charger),
                    fullIn = if (percent >= 100) 0 else fromAndroid ?: estimate,
                )
            } else {
                chargeClock.update(percent, false, SystemClock.elapsedRealtime())
                BatteryStatus(percent, false)
            }
            sendBatteryIfChanged()
        }
    }

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            discoverNext = true
            wake.trySend(Unit)
        }
    }

    /** Screen on or unlocked: the user may want the computer now, so retry at once; tell it too. */
    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            when (intent.action) {
                Intent.ACTION_SCREEN_OFF -> Presence.screen(false)
                Intent.ACTION_SCREEN_ON, Intent.ACTION_USER_PRESENT -> {
                    val wasOff = !Presence.screenOn
                    Presence.screen(true)
                    if (wasOff && session == null) wake.trySend(Unit)
                }
            }
        }
    }

    private fun deviceName(): String =
        Settings.Global.getString(contentResolver, Settings.Global.DEVICE_NAME)?.takeIf { it.isNotBlank() } ?: Build.MODEL

    private fun deviceType(): String = if (resources.configuration.smallestScreenWidthDp >= 600) "tablet" else "phone"

    private fun notification(state: LinkState): Notification {
        val text = when (state) {
            is LinkState.Connected -> getString(R.string.notif_connected, state.computer)
            is LinkState.Connecting -> getString(R.string.notif_connecting, state.computer)
            is LinkState.Pairing -> getString(R.string.notif_pairing, state.computer)
            is LinkState.Offline -> getString(R.string.notif_offline, state.computer)
            is LinkState.Unpaired -> getString(R.string.no_devices)
        }
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)
        val sendClip = PendingIntent.getActivity(
            this, 1,
            Intent(this, SendClipboardActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_IMMUTABLE,
        )
        // Android requires this notification while connected; the app has switches to hide it
        // from the shade or the lock screen (StatusPrefs).
        val hide = PendingIntent.getActivity(
            this, 2,
            Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val shade = StatusPrefs.inShade(this)
        return NotificationCompat.Builder(this, if (shade) CHANNEL else HIDDEN_CHANNEL)
            .setVisibility(
                if (StatusPrefs.onLockScreen(this)) NotificationCompat.VISIBILITY_PUBLIC else NotificationCompat.VISIBILITY_SECRET,
            )
            .setSmallIcon(R.drawable.ic_stat_continuum)
            .setContentTitle(text)
            .setContentText(getString(R.string.notif_hint))
            .setContentIntent(open)
            .addAction(0, getString(R.string.send_clipboard), sendClip)
            .addAction(0, getString(R.string.hide_notification), hide)
            .setOngoing(true)
            .setSilent(true)
            .setPriority(NotificationCompat.PRIORITY_DEFAULT)
            .setOnlyAlertOnce(true)
            .build()
    }

    companion object {
        private const val TAG = "Continuum"
        private const val CHANNEL = Channels.CONNECTION
        const val HIDDEN_CHANNEL = Channels.CONNECTION_HIDDEN
        const val ACTION_REFRESH_STATUS = "io.github.sharjeelmazhar.continuum.REFRESH_STATUS"
        private const val NOTIFICATION_ID = 1

        /** Retry at least this often while on a network; joining a network retries at once. */
        private const val MAX_BACKOFF_MS = 60_000L

        /** The same with the screen off: turning it on retries at once. */
        private const val MAX_BACKOFF_SCREEN_OFF_MS = 10 * 60_000L

        /** Look the computer up on the LAN (about 4 s) only on every this many failed attempts. */
        private const val DISCOVER_EVERY = 4
        const val ACTION_PAIR = "io.github.sharjeelmazhar.continuum.PAIR"
        const val ACTION_UNPAIR = "io.github.sharjeelmazhar.continuum.UNPAIR"
        const val EXTRA_URI = "uri"
        const val ACTION_SEND = "io.github.sharjeelmazhar.continuum.SEND"
        const val ACTION_MIRROR = "io.github.sharjeelmazhar.continuum.MIRROR"
        const val EXTRA_URIS = "uris"
        private const val UPDATE_NOTIFICATION_ID = 2
        private const val WAKE_PREFIX = "continuum-wake 1 "

        fun start(context: Context) =
            ContextCompat.startForegroundService(context, Intent(context, ContinuumService::class.java))

        /** Mirror tile: ask the paired computer to mirror this phone. */
        fun requestMirror(context: Context) =
            ContextCompat.startForegroundService(context, Intent(context, ContinuumService::class.java).setAction(ACTION_MIRROR))

        /**
         * Brings the connection back when Android restarts one of our helpers (notification
         * access, accessibility) on its own, e.g. after an app update on phones that don't
         * deliver MY_PACKAGE_REPLACED (MIUI). Harmless when already running.
         */
        fun ensure(context: Context) {
            if (PairedStore(context).load() == null) return
            runCatching { start(context) }.onFailure { android.util.Log.i("Continuum", "can't restart the connection yet: $it") }
        }

        fun pair(context: Context, uri: String) = ContextCompat.startForegroundService(
            context,
            Intent(context, ContinuumService::class.java).setAction(ACTION_PAIR).putExtra(EXTRA_URI, uri),
        )

        /** Queues files for the paired computer. The read permission travels with the intent. */
        fun sendFiles(context: Context, uris: List<Uri>) {
            val intent = Intent(context, ContinuumService::class.java)
                .setAction(ACTION_SEND)
                .putParcelableArrayListExtra(EXTRA_URIS, ArrayList(uris))
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            intent.clipData = ClipData.newRawUri(null, uris.first()).apply { uris.drop(1).forEach { addItem(ClipData.Item(it)) } }
            ContextCompat.startForegroundService(context, intent)
        }

        /** Re-posts the connection notification after its switches changed. */
        fun refreshStatus(context: Context) {
            if (PairedStore(context).load() == null) return
            ContextCompat.startForegroundService(
                context,
                Intent(context, ContinuumService::class.java).setAction(ACTION_REFRESH_STATUS),
            )
        }

        fun unpair(context: Context) = ContextCompat.startForegroundService(
            context,
            Intent(context, ContinuumService::class.java).setAction(ACTION_UNPAIR),
        )
    }
}
