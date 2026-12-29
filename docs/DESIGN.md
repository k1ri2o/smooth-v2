# How Desktop Bar works

## Design goals

1. Save Explorer's state before hiding its taskbar. Keep the recovery process independent of the main shell.
2. Sleep in `GetMessageW` between events. Start work only for enabled features and stop display-specific work when it is out of view.
3. Run animations on the Windows compositor so a busy application thread can still show smooth motion.
4. Keep decisions that do not need Windows in `core` and cover them with tests.
5. Use Windows interfaces for integration. Make changes to other apps' settings explicit and reversible.

## Crates

```
motion   springs; no dependencies            ┐
shapes   colours, palettes, rectangles       ├ MIT or Apache-2.0, usable on their own
compose  glass, text, small moving parts     ┘
core     settings, dates, search, parsers, which button belongs to which window
platform windows, keys, sound, media, network, taskbar, tray
shell    state, views, input, and the loop that ties them together
```

`compose` knows nothing about the shell, `platform` draws nothing, and `core` has no Windows in it.

## Idle memory

The shell shares matching window artwork while keeping original icon hashes for window grouping. It keeps a separate budget for inactive app icons and releases GPU uploads before evicting the least recently drawn copies. A clipboard preview and a drag can share a compressed PNG without cloning it.

After startup, panel closure or image activity, a delayed cleanup drops inactive images, trims Direct2D and DXGI resources and asks the heap to return freed memory. It skips active drags, open panels and fullscreen displays. If the private working set remains large, Windows can also reclaim resident pages. This request is rate-limited to once in two minutes. Busy panels and fullscreen sessions defer cleanup until they close. A request inside the cooldown gets one later check if private memory remains high. It does not limit committed memory or discard clipboard entries.

## One screen

Each monitor has a pair of windows covering it. The display window shows the tree of visuals and lets clicks pass through.
The transparent input window has a region cut to the bar and panels. Clicks elsewhere reach the desktop or the application underneath.
The two windows stay out of the task switcher. The window manager supplies live thumbnails through `compose/thumbs.rs`.

The row layout works in device-independent pixels. After fitting the panels and discarding any optional widgets that no longer fit,
it centers the visible span on each monitor. Fractional positions survive until conversion to physical pixels. A separate
Show Desktop corner stays at the screen edge. Each application owns the full width of its slot, including the gap between icons.
The identity of the pressed application survives changes to the accessible label while the pointer is down.

## Glass

A `Glass` shares position, size and corner radius across its backdrop, tint, rim and content. Bar items, panels and
menus have no drop shadows. Drag feedback uses a separate visual. Unrelated menus use separate surfaces.
Navigation within one panel prepares the new page or list off the visual tree and detaches its predecessor in
the same refresh. On a local switch, the old island retreats while the next one expands. A replaced
popup can keep one empty backdrop below the row until its fade ends. Detach both page layers and
all old hit targets immediately. A monitor change or fullscreen suspension clears that backdrop.

On both Windows versions the floating preference decides placement. Compute the closed row first.
For in-bar panels, reserve space in the owner's slot or alongside its group. Take any shortfall from
the app strip by tightening button spacing, then by moving whole buttons into More apps. Keep a
separate viewport on that display until dismissal. Never resize the artwork or overwrite the plan.
When even Start and More cannot fit beside the panel, unfold a joined frame toward the desktop
without moving the row. A hidden trigger falls back to the central visible island on that display.
Keep the chosen geometry through nested navigation, title changes and search. Use the same
coordinates for painting, input and the pointer leave timer.

Bottom menus share an input origin while switching. Size the invisible input window for the Start grid
or the tallest menu opened in this sequence. Limit the extra height on short displays. Only the active
buttons and panel belong to the Windows input region. Dismissal returns to the compact bounds.
Fullscreen suppression and the reveal button use their own tight bounds.

On the first opening and final dismissal, change the input bounds during the
[window-position message](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-windowposchanging)
sent by [SetWindowRgn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowrgn).
Only the target window on the calling thread consumes the pending bounds. Verify the result and
use a separate move if Windows overrode the placement. Retain the previous region on failure.

Floating Start animates from the live grid button on the selected monitor. Inline Start uses the closed
row without changing icon positions, overflow or widget widths. Extend the inner edge of the app strip
down or up. Match the strip width between 420 and 640 logical pixels, constrained by the viewport.
The dock and menu keep separate input pages on a single backdrop. Use one continuous outline when
the two widths differ. Bind the outline and page to the app strip's animated centre so they stay
together as another island retracts. Reuse the same outline when reopening during a retreat.
A small input bridge covers the join and the icons stay inside the dismissal guard.
Pins and All apps use the same column calculation during drawing and scrolling.

Win+V uses the music island and Calendar uses the clock. Re-resolve each trigger after closing another panel,
even if only its animation is still in progress. With an absent trigger, use the center of the configured
edge on that display. Music retains its own Stash or to-do selection.

The live backdrop samples the windows behind the shell. The wallpaper option shows a blurred image instead. Solid mode also applies
when Windows transparency is off. Menus can overlap panels within the same window, so `Glass::over` adds a second blur there.

## Movement

`motion` describes springs by angular frequency and damping, and keeps an exact model of each one that runs. When a movement is
interrupted, the model supplies the position and the velocity at that moment and the next spring starts from there. This avoids asking
the compositor, whose answer would be a frame old.

Each bar item sits in a carrier (`compose/play.rs`). Hide and reveal move it vertically at a constant width. A reversal
uses the current position without replaying the entrance delay. App icons use separate layers for movement along the bar,
magnification, and click feedback. A button's highlight follows its own animation. Windows' reduced-motion setting takes precedence.

## Painting

Views draw with Direct2D and record clickable regions, accessible names and animated elements at the same time. Hit testing,
keyboard focus and screen readers use that record. Long views paint the visible strips. Each surface subscribes to a set of
topics, so a clock tick can update the time without repainting app icons.

Window procedures queue events. The main thread processes them, updates state, paints changed surfaces, publishes accessibility
information and waits again. Keep the dispatcher queue alive for the lifetime of that thread. A sent Windows message can run a
window procedure without returning from `GetMessageW`, so the procedure also posts a wake-up message.

File queries, icon loading, media sessions and system controls use background workers. File search is opt-in. Search file icons
have their own cache keys so closing Start can discard them without evicting pinned icons. Late replies for closed searches are ignored.

## Music spectrum

Windows media sessions supply the current track, cover and transport controls. The spectrum is a separate setting.
Both default to on for new configurations. The shell starts the analyzer only when playback is active, a spectrum is visible,
and neither game mode nor reduced motion suppresses the animation.

`platform/audio.rs` ranks active output devices using the player session, default device and peak level. WASAPI loopback
receives the mixed output of the chosen device, which can include sounds from other applications. It never uses a microphone.
The worker combines channels in a 2,048-sample ring buffer, applies a Hann window and computes an FFT. Seven bands span
40 Hz to 14 kHz. Per-band peak tracking, fast attack and slower decay keep the response legible across different volumes.
Only the seven levels reach the UI, about 30 times a second. The audio stays in memory and is discarded without being saved.

## Window identity

The window list retains Windows stacking order for coverage and app clicks. The Alt+Tab picker keeps a separate
list of recently active window handles and process IDs in memory. It freezes the list and ignores transient focus changes during a gesture. It drops
closed or recycled windows. Startup falls back to ordinary windows before untouched topmost windows.

Task grouping prefers exact app IDs and profile shortcuts. Unpinned numbered browser profiles and hosted apps can
share the same executable. A worker resolves window icons with bounded waits. Comparing their visible pixels separates
distinct task icons without splitting windows merely because their titles or icon handles differ. Results carry a
request number so delayed icons cannot be assigned to a new owner. Pins keep the launcher separate from the group
identifier. Numbered Chromium profiles use a validated numeric profile argument. An icon by itself tells the bar how
to group a window, but only the underlying launcher or a shortcut can recreate it.

## Keys

The low-level keyboard hook has a thread to itself and only runs a small state machine (`platform/keys.rs`, tested key by key). If the hook did
not return within the time Windows allows, it would be removed without notice, so nothing else may happen there. The machine also compares
its idea of the held keys with the real one, since key releases disappear behind the lock screen and administrator prompts.
A release goes where its press went so a modifier cannot stay down for every program.

For Alt+Tab, the hook marks the switch as active on the first Tab press. The shell selects a candidate relative to the
current foreground window or its owner immediately. It waits 90 ms before drawing the picker. Releasing Alt during
that interval still activates the selected window if it exists. A pointer already over the picker has to move before
it can change the selection.

Win+V requires both clipboard history and the shortcut setting. Win+N requires notification history and Windows key integration.
Win+Shift+S and Print Screen keep their Windows behavior. The Screenshot action closes the panel and invokes
`ms-screenclip:` after a short delay. The shell holds the current bar visibility until the native capture windows close and focus settles.
For a top bar, UI Automation requests a move only from a compact native toolbar that reports it can move.
The full-screen capture surface stays in its original coordinates.

Windows opens its own Start when Win is released and no other key came in between, so a key without a meaning is slipped in. While some games
run, even minimised, Windows takes no keys from other programs. That is tried out at every press of Win. If it fails, Windows never hears
that Win is down, and what it would have done with Win+E and the like is done by the shell (`Key::Native`). In a game only Win on its own and Alt+Tab
are taken, everything else stays with Windows.

For a bare Windows key tap that Desktop Bar handles, send the mask and the matching left or right key
release together before requesting focus. Keep the physical release if Windows rejected its substitute.
A failed mask leaves the tap with Windows. Preserve ownership across game and desktop transitions.
Listen for launcher visibility through [IAppVisibility](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-iappvisibility)
and check the foreground Start host independently. Re-read visibility after a notification because focus
may have switched again. When Windows opens Start, remove the active or fading Start page immediately
without refocusing the game. Leave the closing keystroke to Windows. Chords keep their physical releases.

Only explicit setup, session enablement and removal (including uninstall) can request a
[Windows elevation prompt](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/ns-shellapi-shellexecuteinfow).
For one session the bar verifies and locks the embedded helper through approval. Installed copies
also offer a one-time setup. Setup checks the account and writes the helper to a protected per-user
folder under Program Files. It registers a visible, on-demand [interactive task](https://learn.microsoft.com/en-us/windows/win32/taskschd/security-contexts-for-running-tasks)
with one fixed executable, working directory and argument. There are no triggers or saved credentials.
The account has read and execute access. Administrators and SYSTEM can change the task and files.

On startup a worker checks the task, account, executable hash and file permissions. It requests
the verified task in the [current session](https://learn.microsoft.com/en-us/windows/win32/api/taskschd/nf-taskschd-iregisteredtask-runex)
only when Windows key handling is on. A missing or broken setup never prompts at startup.
An ordinary update retains the approved image. A transient host property pair identifies a new
request, and a mutex signals unexpected helper exit. The helper checks the host window class,
process, user and elevation. It waits on the parent process and a stop event, with a message loop for
physical key taps. The normal hook yields claimed Windows presses. A bare tap must start and finish on
the same elevated foreground window under the same account. Any other press cancels it. The helper
receives no executable paths or launch requests. Four local session events carry ready, stop, claim
and tap signals. The bar rejects stale generations and late taps, then uses its normal Start routing.
This keeps [input privileges](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)
separate from the launcher, clipboard, game detection and updater.

Not everything that changes the volume is a key. A gesture on the touchpad goes straight to Explorer, which shows its bubble. When that window
appears and the volume changes at the same moment, the window is hidden and the pill speaks instead (`core/bubble.rs`). One without the other is
somebody else's business: a program that sets the volume by itself, or the brightness, which has the same window.

## Window activation

A bar click reads the current foreground window, its root owner and the minimized state before deciding whether to launch,
raise, cycle or minimize. A closed handle is discarded. A visible, activatable dialog can receive focus on behalf of its owner.
An invisible or cloaked last-active popup must not divert the click.

Start and search prefer an existing window. For a launch, `App::expect` records the current keyboard owner and visible windows.
Checking for the work area starts on mouse-down. The launch itself waits for a confirmed click. On the new window's creation or activation, refresh the list immediately and check again after 40 ms if the handoff is still pending.
If a new window appears or flashes while the previous owner still has focus, the shell can bring it forward. An explicit selection
cancels the pending handoff. Windows ultimately controls which applications may take foreground focus.

## Taskbar

Opening a newer local copy with no arguments checks for an older Desktop Bar host on the default profile.
A confirmation shows both versions before a per-user install and restart. A manual upgrade checks the host
process again before requesting exit and rechecks the target after exit in case a pending update was installed.
Test profiles and startup launches skip this prompt.

At sign-in, a logon trigger scoped to the current user starts the installed executable with `--startup`. It uses the interactive token with normal privileges, no delay and no execution time limit. A repeat request exits quietly. The installer registers the task before removing a previously enabled Run entry. Settings and the welcome screen query the scheduler only when needed.

The UI can start before Explorer. Wait for the primary taskbar owned by Explorer before saving state, registering the work area or creating the tray host. A taskbar notification wakes the handoff immediately. A 250 ms timer retries if no notification arrives. Compare both the window handle and process ID to tell an Explorer restart from another notification for the same taskbar.

1. `hide` writes the current state of the taskbar to `taskbar.txt`, then sets it to hide itself and hides its windows. While the file
   exists there is something to put back.
2. The build embeds a small `desktop-bar-recovery.exe`. During startup the shell checks its local copy against the embedded bytes and starts it while setting up graphics.
   An intermediate process starts the independent waiter, then exits. The waiter uses an inherited process handle and signals readiness before the shell takes over.
   On a clean exit it releases the main executable immediately. If the shell crashed or left a recovery file, it asks the original executable to restore Explorer.
   Recovery yields to a replacement instance and can retry for up to ten minutes if Explorer is down.
3. If both die, the next start (or `desktop-bar --restore`) finds the file.
4. If Explorer restarts, it broadcasts `TaskbarCreated`. The new taskbar is hidden again.

The `taskbar` worker serializes Explorer requests. The UI allows up to 300 ms for the initial handoff and up to two seconds for Explorer restoration on exit. The launch worker allows up to 80 ms for a pending repair on the requested display. A repeat launch returns as soon as the host acknowledges it. A retiring host signals the caller to retry.

The bar uses a Windows AppBar to keep maximised windows clear of its top or bottom edge. A bar that hides by itself reserves nothing.
Each display tracks its last requested rectangle and any pending placement. Recheck after Explorer settles, on work-area notifications and before a launch.
An ordinary foreground app takes precedence over a stale fullscreen entry in the window list. Keep an existing reservation for up to 120 ms if a new window
briefly appears fullscreen. On Windows 11, retain a settled reservation only while a confirmed presentation already fills the monitor with both its client and outer frame. A missing or pending reservation stays off under the game. Release the edge for displaced games or games limited to the work area.
Opening Start over a game leaves that game's edge free. Pending placements expire if the bar goes away or the monitor, resolution or DPI changes.
A settings rebuild releases the old reservations while their windows are still valid. Keep a covered display clear for 320 ms through a mode switch, using the display name if its monitor handle changes.
At shell creation, check maximized apps against the actual top reservation. Recheck the foreground app after activation, resize and work-area changes. On Windows 11 a confirmed background presentation can leave the work area equal to the monitor. In this case fit the foreground app and any eligible maximized apps stacked above the game, leaving the game and global work area unchanged. Recheck focus and stacking order before applying a correction. Each window has its own retry budget.
Require a maximized, resizable, unowned frame. Accept unequal outer borders only if DWM confirms the visible frame exactly matches the display. A frame may also be offset by exactly the signed bar height with positive outer borders. Anchor both edges to the monitor so a shifted window fits without clipping. If the client covers the whole display, also require exact client bounds, a positive invisible border and either a system menu or a Chromium frame with a minimize button. On such padded Chromium frames, send the inset with `SWP_NOSENDCHANGING` to keep the app from rewriting the proposed bounds to the full screen. Windows still sends the final size change. Skip games, overlays, popups and active drags. Keep the opposite edge, focus and z-order intact. Limit asynchronous retries independently of fullscreen position corrections.
On Windows 11, a maximized Chromium frame without a system menu may expose its Mica backdrop through the floating bar. An inactive custom frame such as Discord's can also paint its resize border into a settled native reservation, even without a game. Match the client and outer frame against the exact reserved edge. Skip custom regions, owned windows, overlays, active drags and fullscreen clients. Suppress non-client drawing for a matching inactive custom frame, leaving its backdrop and geometry alone. Matching Chromium frames also need the Mica backdrop disabled, including while active on a virtual edge. Per-window properties record the type and owner PID for recovery. Restore the affected attributes when the match ends. Windows exposes the original enabled state but not the original rendering policy, so the policy returns to the window-style default. No image sampling runs in the product.

Steam's desktop window uses an SDL popup even when maximized. Fit only an unowned `SDL_app` from `steamwebhelper.exe` with normal desktop controls, matching raw, client and DWM rectangles, and a one-to-four-pixel bottom gap. Keep that gap relative to the display or the previously measured edge when applying the new inset. Skip fullscreen rectangles, overlays and games. The correction uses the same monitor, work area and stacking checks as other desktop frames. Steam has no padded border to trim.

On a normal exit with a background fullscreen app, Windows 11 can give a maximized window its full height while keeping the virtual bar offset. Just before returning the taskbar to Explorer, remember matching padded custom, Chromium and Steam desktop frames on displays with a virtual inset. After the handoff, use the current monitor work area only for an unchanged inset or an exact one-bar translation. Preserve the gap outside Steam's SDL window. Recheck the process, monitor, style, client, placement and drag state. Skip games, fullscreen clients and frames Windows already corrected. The request is asynchronous and preserves focus and stacking order. These measurements live only during shutdown.

When our tray host forwards an app bar message to Explorer, it re-allocates the shared `APPBARDATA` block for Explorer's process and
copies Explorer's updated rectangle back, so in-process, elevated, and third-party app bars work without spawning helper processes.

## Hiding and recovery

Each monitor can show the whole row, a single central pill, a panel or nothing. The input region follows that choice. In
covered mode a brief overlap must last 120 ms before it hides the bar. Explicit hiding and fullscreen coverage take effect
immediately. The hot edge restores the bar unless a fullscreen application needs the edge itself.

Before reserving space, check for an existing fullscreen window. On a coverage change, release or restore the AppBar
strip on that monitor alone. Keep listening for size changes on the foreground thread to catch transitions such as F11.
Check the current foreground, its owner and the remaining windows in stacking order for each monitor. Include untitled render surfaces but skip non-covering owned dialogs and floating utilities. A window spanning two displays can cover both. A normal foreground application takes precedence on its own display.
On Windows 11, distinguish the visible bar from its AppBar reservation. When a regular app takes focus over a monitor-sized
borderless client, show the bar but keep the work area at full size. This avoids an Explorer work-area change that can move
the game on Alt+Tab. Check the last presentation handle first, then the current window stack. Always validate live bounds,
styles, visibility and ownership. Ignore minimized, cloaked and desktop-hidden clients. Check eligible maximized windows
above the game, including captionless Chromium frames with the same one-to-four-pixel bottom gap in both the client
and the visible DWM frame. Fullscreen clients lack that gap. Below a background game, correct only a padded
maximized desktop frame displaced by exactly one bar height during taskbar handoff. Require the same translation
in the DWM bounds, a separate process and an unchanged fullscreen window above it. Leave all other hidden frames alone.
When a fitted app leaves the bar strip exposed, fill
the gap on the existing click-through layer. Skip this fill if a nearer window occupies the edge. On an edge or
size change, remember the previous frame only for maximized windows that matched it. Check the owner, display,
live bounds and work area again before adjusting that frame. A change to another program's reservation takes
precedence. Restore the reservation when no fullscreen client remains. Windows 10 continues to use visible coverage alone.

On Windows 10 check the first maximized desktop frame on each uncovered display with a requested edge. A smaller
foreground app can leave another title bar exposed. Before moving a background frame, revalidate its process,
monitor, visibility and stacking order. Use the existing work-area checks for lost reservations. Accept the previous
bar height or edge briefly after a rebuild, and preserve space reserved by other app bars.

A frameless window with both window and client sized to the monitor can open at the work area's origin. If its only
displacement is exactly one or two scaled strip heights along the configured edge, the shell checks its foreground
status and geometry again and requests a move to the monitor origin. The request preserves size, focus and z-order.
The shell rechecks after the asynchronous move and caps each correction at three attempts. The previous signed strip size stays eligible for two seconds during a settings or display change. Only exact offsets qualify for a move. Trials and hands-off checks skip position corrections.

A fullscreen app suspends pointer input on the covered screen. The other screens remain interactive. When Show Desktop puts
the desktop above an application, that application no longer counts as covering the bar. The native Windows snipping overlay
is excluded from the coverage decision so it does not trigger auto-hide.

A display change builds a complete replacement set before dropping the previous overlays. If the display list is temporarily empty,
the shell retries. After three failures during a normal session it gives control back to Explorer. Only a successful rebuild may
take over again.

## Moving windows

A preview dragged out of the bar becomes a card of its own (`Overlay::haul`). It follows the pointer without a spring, on every
screen it touches, so between two screens each shows its part. The outline is where the window will go; no outline means that
letting go changes nothing: over the bar, over the place the preview came from, or on the same screen for a maximised window.

`wins::landing` works that out from the window as it is now, and `wins::move_to` does it. An ordinary window keeps its size,
corrected for the scale of the other screen, and its invisible edges do not count. A maximised one has to be restored first:
Windows keeps it on its screen otherwise. Everything is posted, never sent, so a program that hangs cannot take the bar with it.

The live picture is moved, not registered again, or it would blink with every step of the mouse.

## Notification-area icons

Programs send their icons to the window of class `Shell_TrayWnd`. Desktop Bar has one of the same name in front of Explorer's, reads each request, and
passes it on unchanged, so Explorer stays up to date and takes over without a gap when Desktop Bar ends. The layout of those requests is
not documented by Microsoft; the notes of the [ManagedShell](https://github.com/cairoshell/ManagedShell) project (Apache-2.0) were the source.
The parser accepts any bytes without panicking.

## Uninstalling

Windows has a list of apps and a list of uninstallers, and nothing that ties one to the other. `core/removal.rs` does, by the name without its
version, the program the entry shows as its icon, and the folder. A folder that holds several entries proves nothing, and two entries that fit equally
well are none. Then, and for everything without an entry, the menu leads to *Installed apps* in the settings of Windows.

Packages are removed by Windows directly, games by Steam, and the rest by their own uninstaller. Quite a few of those ask nothing, so Desktop Bar does, and
names what the entry says: “Git”, not the “Git Bash” that was clicked. As uninstallers copy themselves elsewhere and end at once, the end of the
process means nothing. An app counts as gone when its entry is, and only then do its pins go.

## Optional history and notification access

The default configuration leaves history and notification access off. Enabling clipboard history registers
the listener and records the clipboard sequence number. Earlier contents and duplicate notifications are skipped.
The reader checks that the same opt-in is still active before opening the clipboard, after acquiring it and before returning
the result. The Windows clipboard and OLE drop paths honor private formats and reject nonlocal file lists. The clipboard
reader also skips known password managers. Text filters catch likely credentials but can miss secrets. Image contents
are never checked for passwords. Copying a suggested login code sets Windows clipboard history and sync exclusions.

The screenshot setting controls shortcut timing and the pill preview. Even if the Snipping Tool editor already has focus,
the first image gets a preview. Recent edits of the same dimensions can replace an unpinned image from that editing session.
The app uses OLE copy semantics to drag a file into a target. A canceled drag returns the thumbnail to the pill.

Unpinned entries live in memory until exit or expiry. Defaults are 72 hours after the last copy, 150 text and file entries and 60 pictures. Pinned items are exempt from configurable counts and expiry. Byte limits remain in force. The serializer filters entries again so only eligible pins persist. The Windows account's DPAPI protection
covers both `stash.dat` and pinned image bytes. The WIC encoder writes directly to memory. Drag, open, edit and reveal
can export a plaintext PNG on demand. Export cleanup runs after 15 minutes, when an entry is forgotten and on exit.
Removal is best effort because a receiving application can still hold the file open.

Text copy confirmation reuses the filtered clipboard event and the existing pill expiry timer. The display state
holds only a deadline. Painting the confirmation leaves the dimensions of the pill and its neighbours unchanged.

Notifications at the clock, notifications in the pill and login code suggestions each require access to the Windows notification
list. The listener runs while any of these options is on. Desktop Bar keeps notifications in memory. Code detection is local
and temporary, and the clipboard history path rejects active code suggestions. Screen time uses the presence of the
Screen time widget in the configured bar order as its switch and records daily time by foreground app. The optional recent
files list comes from Windows when Start opens and is discarded when Start closes.

The UI thread requests consent. The worker obtains its own apartment-local WinRT notification listener. Failure to use a service and a denied permission are distinct states. The shell ignores events from an earlier listener and waits for a successful snapshot, including an empty one, before suppressing Windows banners.

The optional bar-only mode requires notification history, pill alerts and a layout with a pill. It modifies only ShowBanner in existing eligible sender keys under HKCU Windows notification settings. The original DWORD or absence is recorded there before changing the value. Disabling the option, a listener failure, a missed heartbeat, exit, crash recovery, the next normal launch and uninstall restore marked preferences. A later user change to an enabled banner wins. The master notification switch, focus mode, sound and history are untouched. Newly registered senders may show their first banner before the next scan. Windows can change how it interprets per-app settings.

## Layout and the app list

Display overrides persist independently of the default plan. Single-bar mode uses the default. Layout changes reposition content within the existing strip. No app-bar reservation change is needed for dragging, grouping, presets or auto-collapse. The layout interchange document excludes app paths, pins, folder names and monitor identifiers. The app overflow keeps the active window accessible and the editor can group pins without writing to Explorer’s pin list.

## Local usage sources

The limits worker reads enabled sources such as local T3 Code caches, Codex session files, Claude app usage history and
user-specified local JSON files. T3 Code agent alerts use a separate opt-in to read local thread state.
Selecting Claude Code installs a local status-line command in its settings. Desktop Bar saves the previous status-line
value and restoration metadata in `claude-statusline.json`. The command writes only numeric percentages and reset times
for the five-hour and seven-day usage windows to `claude.json`. Disconnect and uninstall restore the previous setting
only if the command still belongs to Desktop Bar, preserving later edits.

## Downloads

The bar treats Downloads as a movable island. Older layouts gain it after Apps once. The panel uses the regular widget
surface and scrollable body. It issues a local scan when opened, after a brief pause in typing and every four seconds
while visible. Closing discards the listing and invalidates any pending response.

The scanner resolves the Windows Downloads known folder without shell verification and checks local residency before
enumerating it. It reads the top-level directory only, including folders. A bounded heap selects the 100 newest matching
entries by the later of creation and modification time. Partial downloads, offline placeholders and reparse points are
excluded. Badges come from filename extensions without asking shell extensions for previews. The drag path uses the same
copy-only Windows data object as Stash and has no clipboard ID. An item must still belong to the current listing and
pass the local path check before a handoff.

## Updates

The updater is the only built-in network client. With automatic downloads enabled, the first check runs
15 seconds after launch. The next check runs four hours after a current result or 15 minutes after
a failed check. Manual checks use the same worker. Trial and test sessions skip both kinds of checks.

Only accept stable releases from `k1ri2o/smooth-v2` with a newer `vX.Y.Z` tag, an exact `desktop-bar.exe`
asset and a matching byte count and SHA-256 digest in GitHub's release metadata. This trusts the
publisher's GitHub account. The checked download normally lives in a private, delete-on-close file.
A read-only profile can keep the bytes in memory. Cancelling or quitting drops the file. Ignore duplicate
or stale completions. Only a click on **Update & restart** can move a ready package to installation.

Save pending edits before the swap. Check the staged image's digest, Windows product metadata and version.
Hold its read-only handle through the rename. Compare volume and file identity at the destination and deny
writes and renames while launching. Looking up the launch path from the running process can otherwise return
the old mapped version. Use the resolved path for version checks. Reject aliases, unexpected backups and
downgrades. Roll back a blocked launch while the current host still owns its windows and single-instance lock.

The successor acknowledges private inherited events, waits for the original process to exit successfully
and takes over the same profile. The version receipt can flag an interrupted install but cannot specify a path
or authorize a retry. Retire the exact displaced file only after the new host starts. Repair an enabled,
misdirected Desktop Bar sign-in entry on a registered installation. Keep disabled sign-in disabled.

The WinHTTP client in `platform/web.rs` disables cookies, automatic authentication and automatic redirects.
It caps metadata at 1 MiB and the executable at 40 MiB. The asset request uses a numeric GitHub asset ID and can
follow one HTTPS redirect to a recognized GitHub release storage host. User data and configuration never supply a URL.

## Device batteries

Only an active bar containing the optional widget requests readings. A worker queries Windows for connected
Bluetooth devices and controller battery reports. It also accepts a bounded local [BatteryHub snapshot](https://github.com/krisgfx9/Wireless-Device-Battery-Monitor/blob/main/docs/yasb.md)
from `%LOCALAPPDATA%\WirelessBattery\status.json`. Both file and snapshot must be less than three minutes old.
Use a single in-flight request, poll once a minute and refresh early on expiration. Dropping the last
active widget clears readings, cancels the timer and rejects stale worker completions. Only current numeric
readings contribute numbers to the bar. The device icon uses the source type, the Windows Bluetooth
[device class](https://learn.microsoft.com/en-us/windows/win32/properties/props-system-devices-aep-bluetooth-cod-major)
or [LE appearance](https://learn.microsoft.com/en-us/windows/win32/properties/props-system-devices-aep-bluetooth-le-appearance-category)
when available, then the name. The [Bluetooth assigned numbers](https://www.bluetooth.com/wp-content/uploads/Files/Specification/HTML/Assigned_Numbers/out/en/index-en.html)
use distinct codes for Classic and LE accessories.

Automatic mode selects up to five current readings, lowest first. Manual mode stores up to five
name-derived keys in selection order, outside shared presets. An empty selection stays empty.
When a pinned device is missing, the user can remove its placeholder. Recomputing the preferred
width on dismissal protects neighbouring buttons and the current pointer target while the picker is open.
No receiver commands, network calls, external processes or history files are needed by this integration.

## Local data and testing

The [README](../README.md) lists the local files and opt-in features. Invalid settings and lists can be saved as
`.broken.toml` or `.bad` before recovery. The shell writes changes through temporary files and renames them in place.
Disabling clipboard history stops new entries. Pinned items can remain in the data folder until explicitly deleted.

See [development checks](../CONTRIBUTING.md) for trial mode, static rendering and test commands.
