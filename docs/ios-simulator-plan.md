# iOS Simulator Plan

**Status: proposed, not implemented.** Phase 0 decides whether the rest goes
ahead. Anything marked *Unverified* needs a probe before code depends on it.

An iOS Simulator tab in the right panel, next to Browser and Terminal. The
user sees and controls a booted simulator without leaving Raku. Later, the
task's agent can use the same simulator to check its own work.

---

## 1. Scope

### Goals

- Show a simulator's live screen in a right-panel tab, without Simulator.app
  or the Screen Recording permission.
- Tap, swipe, scroll, type, and press Home from that tab.
- Pick, boot, and shut down devices.
- Give agents `simulator_inspect` and `simulator_act`, with sharing and
  approvals modeled on browser tabs.

### Non-goals

- **No physical devices, and no Android emulators.**
- **No Xcode older than 27.** Older iOS runtimes are fine if Xcode 27 can run
  them.
- **No building.** Agents already run `xcodebuild` in their own shell. Raku
  installs and launches the result.
- **No bundled Apple code.** Raku loads the frameworks from the user's own
  Xcode at run time and never ships or links them.
- **No reuse of Claude Desktop's helper.** It is Anthropic's own binary.
  Facebook's [idb](https://github.com/facebook/idb) (MIT) is the open
  reference. Any code ported from it keeps its license notice.
- **No erasing or deleting devices** from Raku in this plan.

---

## 2. What we know

Probed on 2026-12-24 with Xcode 27.3 (27C47) and two booted iOS 26.3 devices,
using a throwaway read-only program.

| Question | Result |
| --- | --- |
| Can we read the screen? | Yes. `framebufferSurface` on each device's display port returned a 1206×2622 `BGRA` IOSurface. |
| Do we learn about new frames? | Yes. `registerCallbackWithUUID:damageRectanglesCallback:` fired only when the screen changed: up to 36 times in 3 s on an active device, and once in 62 s on an idle one. |
| Is each frame a new surface? | Apparently not. The surface's seed rose by one per callback, so frames are drawn in place. |
| Does the hardened runtime block the frameworks? | No, with an ad-hoc signature and the hardened runtime on. Both are signed by Apple. *Unverified* with the release identity. |
| Are the input entry points there? | `SimDeviceLegacyHIDClient` and the `IndigoHIDMessageFor…` mouse, button, keyboard, and scroll functions resolve. *Unverified:* no input was sent. |
| Can GPUI draw the frames itself? | Not directly. `paint_surface` in the pinned revision accepts only `420YpCbCr8BiPlanarFullRange`, not `BGRA`. |

Two framework locations matter:

- `CoreSimulator.framework` is in `/Library/Developer/PrivateFrameworks`.
- `SimulatorKit.framework` is in `Xcode.app/Contents/SharedFrameworks` in
  Xcode 27.3. *Unverified* for 27.0, so check
  `Contents/Developer/Library/PrivateFrameworks` as well.

---

## 3. Architecture

```text
Raku.app
  RightPanel ── SimulatorView (GPUI: toolbar, picker, states)
                    │
                SimulatorHost (NSView + CALayer below the GPUI overlay)
                    │  XPC: JSON messages, plus the IOSurface once per surface
                    ▼
raku-simulator.xpc  (one process, all devices)
                    │  dlopen
                    ▼
CoreSimulator + SimulatorKit  ──  booted devices

simctl: list, boot, shut down, install, launch, screenshot, record
```

### Why a separate process

These are private Apple APIs that can change in any Xcode release. A bad call
crashes the process that makes it. In a helper, that interrupts the simulator
tabs; in Raku, it costs the user every running task.

### Why an XPC service

The app needs the simulator's IOSurface itself, not a copy of its pixels. XPC
can carry one with `IOSurfaceCreateXPCObject` and
`IOSurfaceLookupFromXPCObject`. macOS also starts a bundled service on demand
and reports when it dies. *Unverified* for simulator surfaces (probe 0.2).

If that fails, the fallback is to load the frameworks inside Raku. That gives
up crash isolation, and any signing exemption would then apply to all of Raku,
so it needs a fresh decision rather than a quiet switch.

### Why a native view

`WebviewHost` in
[raku-browser](../crates/raku-browser/src/host/mod.rs) already places an
`NSView` under GPUI's overlay plane, so menus still draw above it. The
simulator view is placed the same way, but only displays (section 5). Frames
then reach the screen without a GPUI redraw, so an animating simulator does
not re-render the transcript.

### Prefer `simctl` where it works

`simctl` is Apple's supported command line. Use it for everything except the
live screen and input. All calls run on the background executor.

---

## 4. Code layout

### Phase 1

| Where | Change |
| --- | --- |
| `crates/raku-simulator-service` *(new)* | XPC service binary, plus the message types as a small library. No GPUI. |
| `crates/raku-simulator` *(new)* | `SimulatorView`, `SimulatorHost`, the XPC client, and `simctl` calls. |
| [Cargo.toml](../Cargo.toml) | Both crates in `members` and `default-members`; the view crate as a dependency. |
| [right_panel/mod.rs](../src/app/right_panel/mod.rs) | `RightPanelSurface::Simulator(Uuid)`, the launcher and new-tab entries, session cleanup, and a visibility sync beside `sync_browser_webviews`. |
| [command_palette.rs](../src/app/command_palette.rs) | A New Simulator action. |
| [locales](../locales) | All new text, in `app.yml`, `ja.yml`, and `zh-CN.yml`. |
| [bundle.sh](../scripts/bundle.sh), [dev.ts](../scripts/dev.ts) | Build, copy, and sign the service. See below. |
| [release.ts](../scripts/release.ts), [release.yml](../.github/workflows/release.yml) | Build the service, and include it in the executable, architecture, and signature checks. |

Nothing links the private frameworks, so CI needs no particular Xcode.

### Phase 2

| Where | Change |
| --- | --- |
| [model.rs](../crates/raku-protocol/src/model.rs) | `SimulatorInspect` and `SimulatorAct` in `HostToolKind`, with their definitions. |
| [protocol.rs](../crates/raku-protocol/src/protocol.rs) | Raise `PROTOCOL_VERSION` (currently 30). |
| [daemon.rs](../src/daemon.rs) | Add both tools to `desktop_owner_capabilities`. Without this the daemon rejects every call. |
| [driver/mod.rs](../crates/raku-core/src/driver/mod.rs) | `HOST_TOOLS_INSTRUCTIONS` names only browsers and terminals. Mention simulators only when their tools are enabled. |
| [host_tools.rs](../src/app/host_tools.rs) | A third `PanelSurfaceKind`, the policy in section 6, and the surfaces note. |
| [composer.rs](../src/app/composer.rs), [transcript_view.rs](../src/app/transcript_view.rs), right_panel/mod.rs | Replace `is_browser` checks with `PanelSurfaceKind`. Today anything that is not a browser is treated as a terminal, so simulators would get the wrong label, icon, and tab. |

The four provider drivers and Pi's extension build their tool lists from
`HostToolKind`, so they need no simulator code.

### The service bundle

- Its identifier is the app's own plus `.simulator` (`sh.raku.simulator`,
  `sh.raku.dev.simulator`), and the app derives the name at run time. Debug
  and release builds then never share a service.
- Use the C `libxpc` API, which matches `IOSurfaceCreateXPCObject`.
- `bundle.sh` must copy it in **both** profiles. The daemon is copied only in
  release, so do not reuse that condition.
- Debug rebuilds reuse the bundle while the old app is still running. Unlink
  the old executable before copying, as the script does for the app, and add
  the service to the `xattr -cr` list. Sign it before the app.
- If probe 0.4 shows it needs `disable-library-validation`, give that
  entitlement to the service only, never to Raku.

### Service messages

- **Requests:** `probe { developer_dir }`, `attach { udid }`, `detach`,
  `touch`, `scroll`, `key`, `button`.
- **Events:** `surface` (carries the IOSurface, sent on attach and whenever it
  is replaced), `damaged`, `device_gone`, `error { code }`.

Every message carries the attachment ID. The app drops events for an
attachment it has already closed. Attachments to one device are counted, so
closing one tab does not stop frames for another.

---

## 5. Behavior

### Devices and tabs

- A tab shows one device, chosen from a picker grouped by iOS version. Booted
  devices come first, marked with text as well as color.
- Simulators are shared by the whole Mac. Two tabs may show the same device,
  and both see the same screen.
- Closing a tab or quitting Raku only detaches. The simulator keeps running
  and using memory until someone shuts it down.
- The user can shut down any device from the Device menu. An agent can shut
  down only a device it booted (section 6).

### Finding Xcode

- Raku resolves the developer directory with `/usr/bin/xcode-select -p` on
  the background executor and passes it to both the service and `simctl`, so
  they always use the same Xcode. Never hardcode `/Applications/Xcode.app`.
- Start the service only when a tab opens or a cheap check finds Xcode 27 or
  later. People without Xcode never pay for it.
- Check again when a simulator tab opens, in case Xcode was installed or
  switched while Raku was running.

### When it can't run

| State | The tab shows |
| --- | --- |
| No Xcode, or only the Command Line Tools | What to install |
| Xcode older than 27 | "Raku needs Xcode 27 or later", with the version found |
| Xcode newer than the tested versions | The simulator, with a dismissible "not tested yet" note |
| Xcode without an iOS runtime | How to add one |
| Symbols missing or changed | "This version of Xcode isn't supported yet", with the version |
| Service crashed | An error with **Reconnect** |
| Device shut down elsewhere | The device name with **Boot** |

`probe` checks the Xcode version first, then every class, selector, and
function, before anything is used. A missing symbol becomes an error code,
never a crash. The app reconnects by itself after a crash, but stops after
three crashes in a minute and leaves **Reconnect** to the user.

### Performance

- **Frames never touch GPUI.** A `damaged` event must not call `cx.notify()`
  or `window.request_animation_frame()`. The layer updates in Core Animation
  or Metal, with implicit animations off.
- Merge `damaged` events so there is at most one layer update per display
  refresh. Nothing ticks when no frames arrive.
- Detach from frames while the tab is hidden, the panel is sliding, or macOS
  reports the window as fully covered. Raku does not track window occlusion
  today, so `SimulatorHost` must observe
  `NSWindowDidChangeOcclusionStateNotification` itself. The `occluded` flag in
  `raku-browser` means something else: a menu overlapping the page.
- Never read pixels on the main thread. Screenshots go through `simctl`.
- `render` reads only stored state: no `simctl`, no XPC wait, no file access.
- Refresh the device list when the picker opens and after Raku's own actions.
  Do not poll.
- Boot progress uses the shared pulse clock and honors reduce motion.

### Input, focus, and accessibility

- The native view only displays. Its `hitTest:` returns nil, so clicks and
  keys reach GPUI, which already handles focus. This avoids the first
  responder workarounds that `WKWebView` needs. *Unverified* (probe 0.3).
- The screen is one tab stop. While it is focused, plain keys go to the
  device, except **Tab** and **Shift-Tab**, which always move focus out. The
  Device menu can send a Tab key. Raku's ⌘ shortcuts keep working.
- A visible focus ring shows when the device has the keyboard.
- Every toolbar control is reachable by keyboard and has a text label. A
  device action always has a button, never only a gesture.

---

## 6. Agent tools

| Tool | Actions |
| --- | --- |
| `simulator_inspect` (read-only) | `list`, `screenshot`, `snapshot` *(gated on probe 0.6)* |
| `simulator_act` | `open`, `tap`, `swipe`, `type`, `press_button`, `install`, `launch`, `open_url`, `shutdown`, `close` |

### Access

- `list` returns the tabs the agent can reach, plus the Mac's devices with
  their name, iOS version, UDID, and whether they are booted.
- Only `open` and `shutdown` take a UDID. Every other action takes a tab ID,
  so an agent cannot screenshot or control a device without a tab.
- `open` boots the device if needed and gives the agent its own tab.
- **A device that is already booted needs no special permission.** The agent
  opens and uses it like any other, under the task's access mode.
- A user's tab is unreachable until the user shares it. This protects the
  tab, not the device: an agent may open its own tab on the same simulator.
  Say so in the sharing menu.
- A share, and any pending approval, belongs to the device shown at the time.
  Switching the tab to another device suspends the share and cancels the
  approval, as changing origin does for a browser tab.
- Writes run one at a time per **device**, not per tab.

### Approvals

| `simulator_act` | Supervised, Auto-accept edits | Auto | Full access |
| --- | --- | --- | --- |
| In the agent's own tab | Prompt | Allow | Allow |
| `install` of an app from outside the project | Prompt | Prompt | Allow |
| `open_url` to an external website | Prompt | Prompt | Allow |
| In a user's tab shared with `Control` | Prompt | Prompt | Allow |
| `close` on a user's tab | Deny | Deny | Deny |
| `shutdown` of a device the agent did not boot | Deny | Deny | Deny |

- Use the strictest row that applies.
- Read-only and Plan mode reject every `simulator_act` call.
- A prompt for every tap would be unusable, so approval cards for `tap`,
  `swipe`, `type`, and `press_button` offer **Allow on this device for this
  task** in every mode that prompts. No other action offers it. Browser cards
  offer their version only in Auto, so this needs its own code.
- An app counts as inside the project if its real path, after resolving
  links, is in the workspace, or in a DerivedData folder whose `info.plist`
  has a `WorkspacePath` inside the workspace. `xcodebuild` writes to
  DerivedData by default, so without this rule almost every install would
  prompt.

### Shutting down

- Raku records which agent booted each device. That agent may use `shutdown`
  on it, even after closing its tab.
- Refuse while someone else's Raku tab shows the device. Raku cannot tell whether
  Xcode or another tool is using it.
- The record is cleared when the device shuts down or Raku quits. After that,
  only the user can shut the device down from Raku.
- The result of `close` says whether the simulator is still running.

### Results

- **Coordinates** are in points, with the origin at the top left of the screen
  as currently rotated. Each screenshot reports the screen's size in points
  separately from the image's size in pixels, because large images are scaled
  down to the same limits as browser screenshots.
- `tap` takes an optional hold time, which makes it a long press. `swipe` takes
  a start, an end, a duration, and an optional hold before moving, which drags
  an item picked up by a long press.
- `install` returns the bundle ID that `launch` needs.
- `open` returns once the device has booted. It can be cancelled, and must
  allow for Antigravity's 120-second approval limit.
- `press_button` accepts `home` in Phase 2. Phase 3 adds `lock`.
- `snapshot` has a node limit. Its text is untrusted input and is marked as
  such, like web page content.

### When the tools are offered

`desktop_owner_capabilities` always lists both tools, because it is sent once
at startup. `host_tools_launch_for_sessions` offers them to a task only when
the cached Xcode check passes, so everyone else pays no extra context. Codex
fixes its tools when a thread starts, so existing Codex threads, and any
started before the check finishes, will not have them.

---

## 7. Phases

### Phase 0: probes (no product code)

Use a simulator created for the purpose, never one of the user's devices.
Run them in this order.

| # | Question | Pass |
| --- | --- | --- |
| 0.1 | Does input work? | A tap, a long press, a drag, a scroll, Home, and typing each have the expected effect. Typing covers capitals, punctuation, Delete, and Return, with Connect Hardware Keyboard on and off |
| 0.2 | Can a surface cross XPC? | The app process shows live frames from the service |
| 0.3 | Does the native view behave? | Smooth animation with no stale or torn frames, and clicks and keys reach GPUI through the view. If assigning the same surface again does nothing, copy into a small ring of surfaces on the GPU |
| 0.4 | Does it work signed for release? | 0.1 and 0.2 pass with the Developer ID signature and the hardened runtime, notarized. Try without entitlements first |
| 0.5 | What happens on rotation, reboot, and shutdown? | We know which event reports each one, whether the surface changes size, whether touch coordinates rotate, and how to trigger a rotation. `simctl` has no command for it |
| 0.6 | Can we read the accessibility tree? | Labels and frames for a sample app. Failure drops `snapshot` only |
| 0.7 | Does it work beside Simulator.app? | Both show and control the same device at once |

**Go or no-go:** 0.1 to 0.4 must pass. Record the results in section 2.

Both frameworks are signed by Apple, and the ad-hoc test ran with the hardened
runtime on, so 0.4 is expected to pass without an entitlement.

### Phase 1: a usable tab

Crates, service, bundling, device picker, boot and shut down, live screen
scaled to fit, tap, long press, drag, scroll, typing, Home, and every state in
section 5.
A device that is already rotated must display and take taps correctly.

*Done when* a user can boot a device, open an app, scroll, and type in it;
killing the service leaves Raku running with a working **Reconnect**; and the
same checks pass on Xcode 27.0, the oldest supported version.

### Phase 2: agent tools

Everything in section 6, for all four providers.

*Done when* an agent can install a build, launch it, tap through a flow,
return a screenshot, and shut down a device it booted, with each access mode
behaving as the table says.

### Phase 3: polish

- Device frame, using the artwork in `/Library/Developer/DeviceKit/Chrome`
- Zoom: fit, actual size, in, and out
- Rotate, Lock, screenshot to the composer, and video recording
- Pinch and two-finger drag with ⌥, as in Simulator.app
- Copy and paste between the Mac and the device
- Chinese, Japanese, and other composed text, probably by pasting it, which
  replaces the device's clipboard

---

## 8. Risks

| Risk | Response |
| --- | --- |
| An Xcode update breaks the private APIs | Probe before use, fail with a clear message, and test each Xcode beta |
| Input functions change signature but keep their name, so the probe passes and the call misbehaves | Keep a list of tested Xcode versions, and show the "not tested yet" note on a newer one |
| Notarization or signing rejects the approach | Probe 0.4 comes before any product code |
| An agent disturbs a simulator the user or Xcode is using | Accepted: agents may use any booted device without a special prompt. The tab shows the agent has control, and an agent cannot shut down a device it did not boot |
| Simulators left running use memory | Agents can shut down what they booted, and `close` reports what is still running |
| Two more tool descriptions cost context on every turn | Offer them only when the Xcode check passes |

---

## 9. Verification

- **Unit tests:** message encoding, view-to-device coordinates (scale,
  rotation, and letterboxing), `simctl` JSON parsing, state changes, the
  approval table, device-bound shares, the DerivedData rule, and who may shut
  down a device. None needs a simulator.
- **Ignored live tests:** boot a temporary device, attach, send input, and
  delete the device afterwards.
- **Performance:** follow [performance.md](performance.md). Compare a
  streaming transcript with the tab hidden, idle, and animating. Hidden and
  idle should match having no tab at all, and animating should add no GPUI
  redraws.
- **Builds:** use the running dev watcher. Do not run Cargo while it is
  building.

---

## 10. Decisions

Made on 2026-12-24:

1. **Raku supports Xcode 27 and later.** There is no fallback for older
   versions.
2. **Agent tools come before polish.** Simulator.app already gives users zoom
   and recording, but nothing gives agents a simulator in Raku.
3. **Agents use booted devices without a special prompt.** The task's access
   mode still applies.
4. **An agent can shut down only a device it booted.** Closing a tab leaves
   the simulator running.
