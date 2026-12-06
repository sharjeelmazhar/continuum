# Progress

> Read this first in every session. Update it before ending a session.

## Current
- **Milestone:** v0.5.14 (6 December 2026): Messages in step with the phone (chats deleted,
  archived or trashed on the phone disappear on the computer; a gone open chat closes; no auto-jump
  to another chat on reloads), small compose icon, new message by name or number. Before that
  v0.5.13 (27 November 2026): cleared transfer notifications come back (one, while
  the transfer runs), real speed (last 3 s) on computer and phone, re-pairing with a computer that
  still knows the phone, no share target for a replaced computer. Before that v0.5.12 (15 November 2026): a reply from the computer clears the phone's copy
  too; content-based reply echo (a quick answer still pops up); resume-race fix. Before that v0.5.11: instant start at login (no greeter daemon, gallery
  preload, 4 s dead-link detection + wake nudge, patient UI retries), right-click "Send to <phone>"
  in Files (Nautilus 4.1 fix), GNOME desktop (DING scripts), Dolphin/Plasma (daemon-managed service
  menu), folders as .zip, inline reply in GNOME (extension) and KDE (inline-reply), reply clears
  the desktop notification, `ping.show` / `continuum-ping`. Before that v0.5.10 (4 November 2026): Phone Mirroring (M9: own app and dock icon,
  borderless rounded window, live mouse/keyboard control, Mirror tile on the phone, Mirror Phone
  in GNOME Quick Settings) and Banking mode, on top of the v0.5 Phone Link-style app. Website on
  GitHub Pages (`website/`), desktop bundle + deb/rpm/Arch + apt/dnf/pacman repos per release.
- **How to release:** bump `desktop/Cargo.toml` version, write `.github/release-notes/vX.Y.Z.md`,
  push main, wait for CI, then push tag `vX.Y.Z`. The Release workflow builds the signed APK
  (versionCode = major*10000+minor*100+patch), bundle and packages, and triggers Pages for the
  repos and site. Local test builds: `assembleRelease -PversionCode=… -PversionName=…` with the
  key env vars (see CLAUDE.local.md); deb: first 41 lines of packaging/build-packages.sh.
- **Distro test (resumable):** serve a local site first (`/data2/vms/continuum-test/site`, built with packaging/build-packages.sh + build-repos.sh + website/install.sh; `python3 -m http.server 8000 --bind 192.168.122.1 -d /data2/vms/continuum-test/site`), then `VM_DIR=/data2/vms KEEP=1 SITE=http://192.168.122.1:8000 scripts/test-distros.sh`; after release, without SITE (fedora, arch, ubuntu GNOME VMs; reruns skip finished steps; results in /data2/vms/continuum-test/<distro>/result.txt).
- **Notification test (VMs):** `VM_DIR=… ADB="… -s <serial>" scripts/test-notifications-vm.sh ubuntu|fedora` (VM running, emulator on adb; machine-specific values in CLAUDE.local.md). It pairs the emulator with the VM, replacing its pairing: pair it back with this PC afterwards.
- **Next task:** owner updates the Redmi (in-app updater) and this PC to 0.5.14 and checks
  Messages with the Redmi's own SMS app (delete/archive a chat on the phone, reply, new message).
  Ideas left out for now (need owner OK): search of all phone contacts in New message (new
  request), dual-SIM choice when no default SMS SIM is set. From 0.5.13: clear a transfer's
  notification during a big transfer (comes back as one, live speed). Earlier
  open owner decisions: phone → PC auto-copy on the Android 17 emulator (canRetrieveWindowContent),
  site URL case (`/Continuum` 404s; renaming the repo breaks apt/dnf sources).
- **Mirroring facts (for debugging):** phone → desktop stream is length-prefixed H.264 on a data
  connection (docs/PROTOCOL.md "Screen mirroring"). Desktop debug: `CONTINUUM_MIRROR_DEBUG=1
  continuum-ui --mirror <id>` (fps, Mbit/s, skipped, and why a stream ended). Phone debug:
  `adb shell setprop log.tag.Continuum DEBUG`, then `adb logcat --pid=<pid> -s Continuum`
  (YouTube floods the shared log, so filter by pid live). Video apps take the hardware encoder
  (CodecException 0xffffffe0): the phone restarts smaller (REDUCED_MAX 1600), then in software
  (SOFTWARE_MAX 1280), full size again every 30 s. On the test Redmi the largest 60 fps size is
  832x1850. Xiaomi phones ask on screen to confirm every `adb install` (owner must tap).
- **Owner preferences learned:** auto-rotate stays off and the phone's Quick Settings order must
  not change (never `cmd statusbar add-tile` on the real phone; check `mCurrentRotation` before
  any `input tap`); no coloured icon tiles (plain symbolic icons, Continuum's own set in
  desktop/data/icons/hicolor/scalable/actions); settings show only what still needs doing
  (except remote control, always shown); explanations as formatted dialogs.
- **Known limits:** Ring can lift the phone's Do Not Disturb only up to Android 14 (Android 15+
  forbids it; alarms still ring through the default "Priority" DND, not "Total silence").
  Android won't let an app hide its own foreground notification: "In the notification shade" off
  minimises it and links to Android settings to switch it off.
- **Testing aids:** `CONTINUUM_SNAPSHOT=/x.png continuum-ui` saves window pictures every 2 s
  (`/x.reply.png` for the quick-reply window); app actions `show-page`, `select-device`,
  `quick-reply`, `send-files`, `present` over `org.gtk.Actions`. The Quick Settings tile was tested
  in a nested `gnome-shell --devkit` with isolated XDG dirs and a D-Bus bridge.
- **Emulator note:** the emulator crashed once in its GPU layer (gfxstream) and restored an old
  snapshot; a snapshot `pre_ring` exists now.

## Milestones
| # | Milestone | Status |
|---|-----------|--------|
| M0 | Toolchains and skeletons | ✅ |
| M1 | Protocol core (desktop) | ✅ |
| M2 | Protocol core (Android) | 🟡 Android 10+ done; 8–9 next |
| M3 | Pairing (QR + SAS) | 🟡 QR done; SAS next |
| M4 | Send files phone → PC (share sheet, device icon) | ✅ |
| M5 | Send files PC → phone (Nautilus right-click) | ✅ |
| M6 | Universal clipboard | ✅ (real-phone check of auto copy pending) |
| M7 | Notifications (allowlist, quick reply) | 🟡 mirror, popup Reply, dismiss done; allowlist next |
| M8 | Calls (iOS-style banner, accept/decline) | ☐ |
| M9 | Phone mirroring (borderless rounded window) | ✅ v0.5.9-0.5.10 (latency measurement, Samsung test left) |
| M10 | Settings, shell tile, find phone, media | ☐ |
| M10b | KDE Plasma support (Dolphin menu, tray widget) | ☐ |
| M11 | Hardening and release | ☐ |

## Log (newest first)
- 7 December 2026: v0.5.14 released (APK, bundle, deb/rpm/Arch, repos, website); CI and Release passed first time.
- 6 December 2026: v0.5.14, Messages. Found on the Android 17 emulator: Google Messages' "Delete" moves a chat to its trash (30 days) and only sets `archived = 1` on the thread; the SMS rows stay, so the computer kept showing deleted chats; restoring changes only the threads table (`content://mms-sms/`, not watched). Phone: `sms.threads` skips archived threads, watcher also on `content://mms-sms/`. Single-message delete already worked (row removed + event). Desktop: small compose icon in a "Conversations" header; reload keeps the open chat by id or number, closes it when gone, never auto-opens another chat except on a fresh load (flag survives a cancelled load); draft cleared when switching chats; New message matches names/numbers of loaded conversations; Messages reloads quietly whenever shown. Verified on the emulator through the real app window (AT-SPI driving): receive (live in the open chat), read, reply from the PC, new number (thread attached after first send), name search, trash on phone → gone live + open chat closes, restore → back. Note: Google Messages on the emulator was frozen (ANR) at first and dropped incoming SMS until restarted.
- 27 November 2026: v0.5.13 released (APK, bundle, deb/rpm/Arch, apt repo, website). CI first failed on cargo fmt (fixed); the Release job hit Maven Central HTTP 429 once and passed on rerun.
- 27 November 2026: Transfer notifications for production. Cleared progress (GNOME date menu "Clear", one notification's close, "Clear all"; KDE/any server) comes back within ~1 s as one new notification while the transfer runs (was: hidden for good); ids the server closed are tracked so a gone one is never "replaced". Real speed: the daemon measures each transfer over the last 3 s against the clock (activity.rs `Speed`, `rate` in Transfers JSON), so resumed bytes don't count, stalls show no speed, bursts don't jump; notification and app button use it; "finishing" at 100 %; no time left beyond 99 h. Android: same 3 s SpeedMeter, notification refreshed twice a second by a poster (stalls show, a swiped/cleared one comes back). Found and fixed: a phone the computer still remembers couldn't pair again (paired elsewhere in between: daemon expected hello and dropped the pairing request silently); a replaced computer's "Send to" stayed in the share sheet. Tests: fake GNOME notification server on a private D-Bus (tests/notifications.rs, fails on the old code), session test for re-pairing, Speed/SpeedMeter unit tests; scripts/test-notifications-vm.sh on Ubuntu 26.04 and Fedora 45 GNOME VMs with the emulator (real Clear button via a test-only unsafe-mode extension, 32 Mbit/s tc both ways, shares through Files → Share): 29/29 each; daemon speed vs bytes moved over the same 3 s: mean ratio 1.000-1.003, every sample within 25 %. Android 17 emulator: shade "Clear all" during a transfer, progress back at once, 3.8 MB/s on a 4 MB/s link.
- 15 November 2026: Mirroring typing (owner's Bug.webm from 4 November, WhatsApp "MessageI also…"): an empty field reports its hint as text with cursor -1 and no ACTION_SET_SELECTION, so reallyHolds() kept it. Now a field without cursor movement whose text is its own hint, or a short single line with cursor -1..1, counts as empty (TextEdit.emptyBehindText). Also node.refresh() before every edit: a held Backspace read stale text and deleted one character. Verified with a test app that mimics WhatsApp's field (hint reported as text, flag off, with/without hintText) through the real mirror.input path on the emulator: empty fields, drafts kept, held Backspace x13, fast one-key typing, Backspace past empty. KDE Plasma 6.8.2 VM (continuum-kde, /data2/vms/continuum-test/kde): Dolphin + desktop Send to menus (top level, spaces, zip, folder, multi) and inline reply (popup and history) pass unchanged; capabilities now asked per notification.
- 15 November 2026: v0.5.12. Tested on the owner's Redmi with real WhatsApp (messages from a second number via WhatsApp Web): typing suite passes (an earlier "lost letters" result was the test FIFO dropping writes), PC and phone replies delivered and close the PC copy, burst of 5 = one popup updated in place. New: after a PC reply the phone cancels the app's notification when its repost shows the reply (own) or after 3 s if unchanged; newer incoming messages keep it (ReplyCleanup, 15 s window). Desktop echo guard was 20 s for anything from the chat, which hid a quick real answer; now only reposts whose text is unchanged or is the reply (is_echo). Transfer: the active mark is freed before share.result, so an immediate resume isn't refused. Session test `interrupted_transfer_resumes_from_checkpoint` flaked 1/15 on one tokio thread (phone's 12 MB write starved the daemon's handshake): runs on 2 threads now (0/40). Emulator (Android 17, test chat app): all three clear cases pass. Xiaomi: new APKs can't be adb-installed without "Install via USB"; installing from the file manager works. `adb shell monkey` turns auto-rotate on: never use it on real phones.
- 15 November 2026: v0.5.11. Slow start at login: the global user unit also ran for the GDM greeter (uid 60578), which held port 47820 until login (16 s wait); now `ConditionUser=!@system` + the daemon exits for uids outside login.defs UID_MIN..UID_MAX. Requests hung 20 s on a dead link: pending requests now fail when the connection drops, any user action probes within 4 s (any pace; no instant kill when switching to fast), and lost links get wake nudges (reconnect < 1 s on the emulator). UI: gallery list cached (`~/.cache/continuum/gallery/<id>/list.json`), daemon preloads list + thumbnails 3 s after connect, read-only requests wait up to 15 s for a reconnect (gallery visible 2.5 s after a cold app start). Gallery copy offered image/jpeg too, so Nautilus pasted one "Pasted image.png": files-only now (image data only for a single received file). Nautilus extension asked for Nautilus 4.0/3.0 only (Ubuntu has 4.1): picks the newest installed version; connected phones only; folders allowed. DING right-click uses ~/.local/share/nautilus/scripts: daemon syncs "Send to <phone>" scripts + KDE servicemenu per connected phone (menus.rs, removed on stop); static KDE menu dropped. Folders → stored zip (folders.rs). Notification flood: GNOME returns a new id when the replaced notification is gone; ids are now kept, dismissed progress stays hidden. Inline reply: GNOME Shell extension (inlineReply.js, InjectionManager on NotificationMessage._addAction, ReplyToNotification D-Bus), KDE inline-reply + NotificationReplied; reply closes the popup and silences the chat's repost 20 s; phone flags `own` (last MessagingStyle message is the user's) so phone-side replies close the PC copy (NotifOutbox counts it as a change). `ping.show` request + "Alerts from your computer" channel (12/min), `Ping` D-Bus, `continuumd ping`, `/usr/bin/continuum-ping`; ~/.local/bin/phone-ping uses it. Transfer button: drawn arrow (up = to phone, down = from phone) with a moving band. Tested: emulator (Android 17) all reply paths, SMS reply sent, PC↔phone text and image clipboard, phone screenshot → PC, folder zip + files via the DING script path, Nautilus paste of 1 and 2 files; GNOME inline reply in a headless nested gnome-shell (banner + date menu). Nested-shell test briefly overwrote the owner's real enabled-extensions (dconf activated outside the test env); restored all 19 at once.
- 4 November 2026: Website redesign: the recording is the hero (1.5x speed; app and phone cut out of the raw take with rounded masks and put close together on the owner's GNOME wallpaper, ~/.config/background "zoom" crop, soft shadows), one Light/Dark switch in the bar for the whole page (follows the system, remembered in localStorage), theme-aware soft shadows (no black box/line around screenshots: drop-shadow on transparent shots), NEW badge, spotlight cards for mirroring + Banking mode, banded sections, hover lift, dates as day month year.
- 4 November 2026: Website + README demo: real GNOME screen recording (org.gnome.Shell.Screencast ScreencastArea, held open by scripts/demo/rec.py; it stops when the caller exits) of the app + phone mirroring on the emulator, mouse driven by ydotool (scripts/demo/take.sh), light and dark (website/video/mirror-*.mp4, 1.5-1.8 MB). Emulator gallery now has 51 Unsplash photos (picsum.photos) + 6 pan-zoom clips made from them. New gallery shots, "Fast, measured on real phones" section (S24 Ultra 57 MB/s PC→phone, Redmi 41 MB/s, 60 fps mirroring), Rust + 150 tests + resumable cards. Mouse settings and theme restored after recording.
- 4 November 2026: README: Phone mirroring section (how to mirror, controls), Banking mode, light/dark images via `<picture>` (hero = desktop window + mirror window, emulator demo content; computer name painted as "My PC" because the phone keeps the name from pairing). Mirroring survived a light/dark switch on the phone. v0.5.10 released after GitHub 500s (outage) and a rerun: APK, bundle, deb/rpm/Arch, apt repo at 0.5.10, website. One CI `cargo test` on main failed once and passed on rerun (flaky test, log not available; find it).
- 4 November 2026: v0.5.10. Mirroring survived YouTube: video apps take the phone's hardware encoder; now rebuilt on the same connection (smaller hardware, then software, full size every 30 s). Full 60 fps resolution and ~0.2 bit/pixel bitrate (up to 50 Mbit/s, encoder-capped, RateControl backs off). Wi-Fi lock (power save off), URGENT_DISPLAY encoder thread, Qualcomm low-latency vendor key. Desktop logs why a stream ended. Tested on the Redmi: 20 Shorts swipes without a drop, 720x1600 hardware at ~55-60 fps during video. Found phone-ping broken (GSConnect gone).
- 4 November 2026: v0.5.9 released (Phone Mirroring, Banking mode, Mirror tile, fixes). CI and Release green; APK, desktop bundle, deb/rpm/Arch on the release; apt/dnf/pacman repos and website updated.
- 4 November 2026: review + fixes before 0.5.9. Desktop announces `mirror.view` (it never advertised mirroring, so the phone's Mirror tile gave up); the phone sends heartbeats / `mirror.request` only to such desktops (older desktops ended the stream on a zero-length frame). Mirror tile asks "Start now" right away and keeps the permission 30 s for the computer; tested end to end on the Android 17 emulator (tile -> PC window -> stream -> close -> notification and service gone). Hint detection never wipes text in fields without selection support. Banking mode keeps saved helpers if switched on twice and matches accessibility entries in short or long form. Remote control row always visible (security). Resize grips measured in surface coordinates (no swinging). Pairing refused while the port isn't bound yet. Stop-then-start race fixed (`stopping`).
- 4 November 2026: M9 polish on the real Redmi. Banking mode confirmed with a real banking app (opens with it on, warns with it off); it also pauses Continuum's accessibility helpers because banking apps check enabled accessibility services. Mirror window: resize from edges/corners keeping the phone's shape, round red close, closes by itself when sharing ends after it was live (no frozen picture). Lag skip now needs a backlog that lasts 250 ms or 10+ frames: Wi-Fi bursts had made it drop ~half the frames (26 → ~50 fps in motion, 0 skipped). Phone reconnects after an app update even where MY_PACKAGE_REPLACED isn't delivered (MIUI): the notification listener and remote-control service restart the connection. Icons: macOS-style coloured tiles with Continuum's own solid SVG glyphs (desktop sidebar, Mirror/Ring), iOS-style coloured tiles in Android settings and the home screen (same colour per feature on both), Quick Settings tiles get their own bank / clipboard icons, new Phone Mirroring app icon.
- 4 November 2026: M9 phone mirroring + Banking mode (ADR-0017), not released yet. Phone: MediaProjection → hardware H.264 (low latency, exact screen shape, new SPS on rotation) on a data connection; permission kept 5 min; "Continuum remote control" accessibility service for taps, swipes, scroll, keys, typing (only while streaming). Desktop: `StartMirror`/`StopMirror` D-Bus (socket pair to the UI), borderless phone-shaped window with rounded corners and soft shadow, bar above the phone on hover (close, back, home, recents, screenshot), Mirror button + `mirror` app action. Banking mode: switch + Quick Settings tile turn developer options/USB/wireless debugging off and restore them (one-time adb grant of WRITE_SECURE_SETTINGS). Real Redmi Note 11 (MIUI): hardware encoder OMX.qcom.video.encoder.avc 864x1920 at 60 fps, ~1.5 Mbit/s for a still UI, desktop shows ~55-58 fps, 0 skipped. Phone Mirroring is its own app (`continuum-ui --mirror [ID]`, app id ...Continuum.Mirror, own .desktop + icon from scripts/render-mirror-icon.py) so it has its own dock icon. Fixed: blank dock icon after the bundle uninstall left a stale ~/.local icon cache. Speed: 128 KiB send buffer for video (no queued lag), adaptive bitrate (backs off when sending blocks >35% of a second), no B-frames, encoder buffer released before sending, desktop skips to the next key frame if decoding falls behind (asks the phone with `sync`), screen kept on (dimmed) while mirrored, typed passwords forgotten on stop. Emulator is encoder-bound (software c2.android.avc: ~10 fps at 862x1920, ~28 at 640); desktop showed every frame it got. Debug: CONTINUUM_MIRROR_DEBUG=1 (UI fps/Mbit/s), `setprop log.tag.Continuum DEBUG` (phone fps, send time), CONTINUUM_MIRROR_MAX. Live touch: mouse drags and touchpad scrolls are one continued stroke (down/move/up). Window is only the phone (no border or shadow); the bar shows only above the phone. Emulator (Android 17): live shade pull-down and back, consent, stream, reopen without asking, tap, scroll, back, typing incl. emoji/backspace, Banking mode on (adb dropped, mirroring kept going) and off. Packaging recommends the H.264 decoder (gstreamer1.0-libav / openh264 / gst-libav).
- 4 November 2026: v0.5.8. Updater opens Android's installer (ACTION_VIEW + FileProvider) from the visible card instead of a PackageInstaller session (MIUI blocked the background prompt; state stuck Installing). Tested 0.5.6-labelled signed build -> 0.5.7 on the emulator incl. Cancel then Install and Play Protect scan. Releases are no longer pre-releases; Continuum.apk + releases/latest link on the site.
- 3 November 2026: v0.5.6–0.5.7. Screenshot watcher reacts to any non-delete MediaStore change (MIUI doesn't flag inserts), detects by folder or Screenshot_ file name, oversized screenshots re-encoded as JPEG; daemon converts JPEG/WebP clipboard images to PNG (image crate, limits). Simulated Pixel, Xiaomi (JPEG), Samsung, vivo, OPPO and a 14 MB Ultra screenshot on the emulator: 6/6. Not yet confirmed on the owner's Redmi.
- 3 November 2026: v0.5.5. Text Size menu (desktop), dark-mode prompt cards (Android 16+ bright containers), installer drops old open-to-all firewall rules, website + README rewritten with demo-content screenshots (emulator only). Verified on this PC: one-line install, phone screenshot to PC clipboard (2 s), PC text to phone, 50 MB both ways with matching SHA-256.
- 3 November 2026: v0.5.4. System packages (deb, rpm, Arch) and signed apt/dnf/pacman repositories on GitHub Pages, published by the Release workflow; one-line installer (website/install.sh); continuumd-update.path restarts the service after updates. Tested install and update on Ubuntu 26.04, Fedora 45 and Arch VMs (GNOME 50/51). Extension declares GNOME 51. Android redesign (home, Settings, notification categories), security fixes (local-only external pairing links, overflow-safe sizes, escaped peer text, connection cap, caller-granted shares, GitHub-only updater, local-only firewall rule), one charging bolt.
- 3 November 2026: Phone efficiency. Adaptive keepalive (`presence` cap/message: desktop pings every 3 s while the phone is in use or a request/transfer runs, else every 30 s with a 75 s timeout; a desktop action at the slow pace probes with a 4 s deadline), phone pings only after 40 s of silence, reconnect backoff up to 10 min with the screen off (screen on retries at once), mDNS on every 4th failure or after a network change, throttled charging watts, app icons once per connection (`notif.icons`), identical reposts skipped, screenshot observer only while connected (inserts only on Android 11+), lazy clipboard parts, HEIC via a temp file, cached photo total and contact photos, update check sleeps until due. Emulator: 3 s pings with the screen on, 30 s with it off, frozen app dropped in under 9 s.
- 3 November 2026: v0.5.2. Raw fetch over data connections (cap fetch.raw, token, SHA-256), Wi-Fi/CPU locks during transfers, 1 MiB chunks, 4 MiB phone socket buffers, transfers button + quiet GNOME progress notifications, phone progress with time left, 49 original phone drawings + model table (hello `model`), autotext in reply boxes, arrow path bar, no duplicate downloads, busy toasts dismissed on completion. Fixed a KDE Connect/GSConnect notification echo loop (DESKTOP_MIRROR_APPS).
- 3 November 2026: v0.5.1. In-app video (GStreamer gtk4paintablesink, falls back to the video player), grid multi-select with right-click Copy/Save (CopyFiles D-Bus method, real file names), 480 px thumbnails, resizable Messages split, contact photos, battery watts/fast/time-to-full with one or two bolts, desktop pings every 3 s (9 s timeout), notification listener rebind, shade switch opens the Android channel switch. Found: the emulator's clipboard sharing overwrote the PC clipboard with empty text (now off in Emulator.conf). Real Redmi: 0.5.0 update, permissions, lock-screen switch, multi-screenshot share to clipboard confirmed by the owner.
- 3 November 2026: v0.5.0. Phone storage browser, videos (streamed to disk, up to 4 GiB), Ring
  (alarm stream, max volume), quick reply from desktop popups, received files on the clipboard
  (gnome-copied-files, uri-list, image, paths), GNOME Quick Settings extension, Apple-style
  battery/status, square/whole-photo grid and EXIF-upright viewer, connection-notification switches,
  website + desktop bundle in releases. Fixed: Android 15+ DND mode left on by Ring (now skipped,
  leftover cleared).
- 3 November 2026: Phone Link-style desktop app: sidebar with the phone (picture, battery) and
  Photos (lazy grid, disk-cached thumbnails, viewer with copy/save/open), Messages (threads,
  bubbles, send, new conversation), Notifications (icons, quick reply, actions, dismiss, clear all),
  Send Files (drop anywhere). Daemon: generic request/reply routing (`Request`, `FetchPhoto`,
  `ListNotifications`, `NotificationCommand`, `PhoneEvent` on D-Bus), GNOME popups for phone
  notifications that close when dismissed on the phone. Android: MediaStore, SMS (read/send,
  contact names, change observer), NotificationListenerService, "On your computer" permission
  section. Fixed: a pairing link was asked again after an app update.
- 30 October 2026: in-app updater (GitHub release list → SHA-256-checked download →
  PackageInstaller session; Android 12+ later updates can skip the prompt). Verified on the
  emulator: 0.4.0 updated itself to 0.4.1. Distribution decided: GitHub only, no Play Store. v0.4.2.
- 29 October 2026: automatic phone → PC clipboard (accessibility copy watcher + 1-px focus
  window, ADR-0016) instead of Shizuku. Emulator (Android 17): 3/3 copies on the PC in < 1 s.
  v0.4.1.
- 29 October 2026: M5 + most of M6. PC → phone files (D-Bus SendFiles, `continuumd send`,
  Files/Dolphin right-click, app button; phone saves to Downloads/Continuum, resumable).
  Transfer ids derived from the files, so re-sharing resumes; unfinished transfers kept 24 h.
  Clipboard text + images both ways (X11/XWayland watcher on the desktop). Owner's logo and
  AirDrop-style device pictures (`scripts/render-device-icons.py`). Progress notifications with
  size and speed; one-tap "Hide" for the connection notification. v0.4.0.
- 29 October 2026: M4 done. Direct Share target per PC, resumable verified transfers
  (8 MiB checkpoints, SHA-256, safe names, disk-space check), GNOME notifications with Open /
  Show in Files. Fixed: TLS session tickets caused resets on close; crash on unreadable shares;
  MIUI Autostart card detection. v0.3.0.
- 29 October 2026: first working connection. Desktop: TLS 1.3 pinned server, QR pairing,
  D-Bus API, GTK device list, mDNS, UDP wake nudge, systemd install. Android: Keystore identity,
  pinned TLS, foreground service, QR scanner, auto-reconnect, LAN discovery fallback, Android 17
  local-network permission. 36 Rust + 9 Kotlin tests, all edge cases above verified. v0.2.0.
- 29 October 2026: v0.1.0 developer preview published on GitHub Releases (signed APK, built by
  `release.yml` on tag push; process in `docs/design/07-build-test-ci.md`).
- 29 October 2026: published to GitHub (public, CI green on both jobs). App ID fixed as
  `io.github.sharjeelmazhar.Continuum` (ADR-0013). Commits use the GitHub noreply email.
- 29 October 2026: M0 done. setup-dev.sh run with apt (JDK 21 is needed for Gradle). Desktop
  workspace builds (ui launches). Docs: SRS, design docs 00-07 with Mermaid diagrams, ADRs
  0001-0012. Android skeleton (AGP 9.5, Kotlin 2.4, Compose BOM 2026.09, compile/target 37,
  min 26) builds, passes tests and lint, and runs on the `continuum-test` emulator.
  `scripts/emulator.sh` and GitHub Actions CI added.
- 29 October 2026: project started. Stack decided (Rust + GTK4 desktop, Kotlin/Compose Android,
  Shizuku for clipboard, GPL-3.0). Roadmap, architecture and protocol draft written.
