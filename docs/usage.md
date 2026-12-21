# Using Softscreen

Softscreen shares screens over your local network between Linux, Windows, macOS, and Android—and from desktop Chrome or Brave—with optional playback audio and low-latency viewer controls.

## Contents

- [Before You Start](#before-you-start)
- [Setting Up a Receiver](#setting-up-a-receiver)
- [Casting from the Softscreen App](#casting-from-the-softscreen-app)
- [Casting to a TV](#casting-to-a-tv)
- [Casting from Chrome or Brave](#casting-from-chrome-or-brave)
- [Connection Recovery and Re-Pairing](#connection-recovery-and-re-pairing)
- [Layouts and Window Controls](#layouts-and-window-controls)
- [Scaling, Zoom, and Pan](#scaling-zoom-and-pan)
- [Rotation and Flipping](#rotation-and-flipping)
- [Copying a Frame](#copying-a-frame)
- [Audio and Playback Modes](#audio-and-playback-modes)
- [Keeping the Screen Awake](#keeping-the-screen-awake)
- [Performance Stats Overlay](#performance-stats-overlay)
- [Keyboard Shortcuts](#keyboard-shortcuts)
- [Configuration File](#configuration-file)

## Before You Start

- **Local network**: Connect both devices to the same local network over Wi-Fi or Ethernet so they can reach each other directly. Guest Wi-Fi networks with client isolation can prevent sharing.
- **Firewall and permissions**: Allow local network access and incoming connections on private networks if your system prompts you. The receiver serves HTTPS signaling on TCP port `62374` by default (or the displayed fallback port if `62374` is in use) and uses direct WebRTC traffic for video and audio.
- **Sending to a Softscreen receiver**: Cast from another Softscreen app or desktop Chrome or Brave. Softscreen receivers cannot accept streams from mobile browsers or built-in casting menus.
- **Receiving on Android**: Keep Softscreen in the foreground while receiving a screen.

## Setting Up a Receiver

Softscreen opens in **Cast** by default and remembers your last mode, **Cast** or **Receive**. Select **Receive** to wait for a connection. While waiting, the **Receive** screen displays the following information.

- Your device name
- The receiver's active address and port (`IP:port` for IPv4 or `[addr]:port` for IPv6, defaulting to `62374`)
- The six-digit **Connection PIN** (when PIN protection is enabled)

If no address appears, connect the device to your local network and check again.

### Receiver Settings and PIN Protection

Open **Receiver** (the arrow-into-square icon in the header bar, or the **Receiver** section in the side panel) to manage access:

- **Connection PIN**: Softscreen generates a fresh random PIN each time it starts and keeps it when you switch between **Cast** and **Receive**. Replace the existing digits by typing or pasting a custom six-digit PIN (leading zeros are preserved, spaces are ignored when pasting a grouped PIN, and it takes effect once all six digits are entered) or select **New PIN** to generate another.
- **Keep This PIN**: Turn this on to reuse the same PIN across app restarts.
- **Require PIN**: On by default. Senders must verify the six-digit PIN before sharing; once connected, playback starts automatically on the receiver with no action needed. Turn **Require PIN** off to leave the receiver open so senders can start sharing immediately after picking a source. Saved across restarts.
- **Show PIN on Screen**: Available during an active session when **Require PIN** is on. Displays the device name, address, and PIN over the video until you turn it off, disable **Require PIN**, or the session ends.
- **Disconnect**: Immediately ends the active incoming session.

Changing **Require PIN** or the PIN digits requires any sender that has not yet established playback to pair again under the new settings.

## Casting from the Softscreen App

1. **Choose a receiver**: On the sending device, select **Cast** to open **Choose a Receiver**.
   - Choose a named row in **Nearby Receivers**, or enter a hostname or IP address under **Receiver Address** and select **Connect**. A lock indicates PIN protection.
   - For a direct Softscreen connection, include the port in `host:port`, `[IPv6]:port`, or an HTTPS URL. Use **Paste** on Android, `Ctrl+V` on Linux or Windows, or `Cmd+V` on macOS.
2. **Verify the PIN**: If prompted, enter the six-digit **Connection PIN** shown on the receiver and select **Verify** (spaces are ignored if you paste a grouped PIN). Repeated PIN checks from the same device are briefly paced, so retries may take a moment. This step is skipped when **Require PIN** is off on the receiver. Select **Cancel** at any time before sharing starts to abort.
3. **Choose what to share**: Under **Choose What to Share**, pick a source. If no source choices appear after a canceled or failed check, select **Check Capture Sources** to retry.
   - Leave **Include Playback Audio** off for video alone, or turn it on to send playback audio where available (Softscreen has no microphone input option). Depending on the platform, playback audio can include other apps even when you share a single window or app.
4. **Start sharing**: Select **Start Sharing** and approve any system screen-capture prompt. Select **Stop** to abort while capture is starting. Once connected, the receiver displays your screen automatically. If the receiver is busy with another active cast, wait until it is free and try again.
5. **Control the cast**: While casting, the **Cast** view shows the live status (**Sharing** or **Sharing without audio**), **Receiver**, **Source**, and **Playback Audio** (**Requested** or **Off**). Turn on **Show Stats** under **Options** (the gear icon in the header bar on desktop, or in the side panel on Android) to see live statistics beside or below the cast card. Select **Stop** (or **Disconnect** on the receiver) to end the cast.

For a bare hostname or IP address, Softscreen matches nearby devices, sends direct mDNS and SSDP queries, and checks for a Softscreen receiver on port `62374`. It waits for replies and combines duplicates. If one protocol matches, Softscreen continues with it. If several match, choose one before pairing. Softscreen never switches protocols automatically. If discovery finds nothing, check the address or enter the port shown on the Softscreen receiver.

### Casting to a TV

Native Linux, Windows, macOS, and Android senders include Google Cast and DLNA support. The browser sender and Softscreen receivers speak Softscreen only. Casting makes no Wi-Fi changes.

- **Google Cast** authenticates the receiver and streams VP8 video with optional Opus audio.
- **DLNA** is buffered and may be unencrypted. Select the labeled DLNA entry to confirm, even when it is the only match. The TV must support live H.264 video in MPEG-TS with optional AAC audio. It fetches the stream from a temporary HTTP port on the sender. Allow this connection on the local network.
- **AirPlay** receivers can appear in discovery, but screen mirroring is unavailable. Miracast is unsupported.

### Sources and Playback Audio by Platform

| Sending device | Available sources | Optional playback audio |
| --- | --- | --- |
| **Linux** | **Screen**, **Window**, and **Extend** where your desktop's ScreenCast portal advertises them. On X11, Softscreen can capture existing screens and windows directly when a portal lacks that source. | Captures the monitor of the default PipeWire output, including other apps and system notifications. |
| **Windows** | **Screen** and **Window** on Windows 10 version 1903 or newer (or Windows 11). **Extend** is not available. | Captures the audio mix playing through the default output device, even when sharing a single window. |
| **macOS** | **Screen** and **Window** (requires standard **Screen Recording** permission). **Extend** appears when virtual display support is available on your system. | Captures playback audio while excluding Softscreen's own sound. Sharing one window can include audio from other windows of the same application. |
| **Android** | **Screen** only (**Extend** is not available). Approve capture in Android's system chooser for each cast, and pick a single app there if your Android version offers it. Android hides protected content automatically. | Uses Android playback capture (requires granting the audio recording permission; no microphone input is captured). Apps must allow capture and classify their audio as media, game, or unknown, and other eligible apps can be audible even when sharing one app. |

### Platform Casting Notes

- **Extended Display (`Extend`)**: On Linux Wayland desktops whose ScreenCast portal supports virtual monitors (such as GNOME), and on macOS where supported, choosing **Extend** adds a temporary virtual display for the cast so you can move windows onto it while using your physical display separately. The virtual display disappears automatically when you cancel, stop, or disconnect. Windows and Android do not offer **Extend**.
- **macOS**: Follow macOS's relaunch prompt after enabling **Screen Recording** permission. When switching back to **Receive** mode, if Softscreen displays **Waiting for screen sharing to stop**, it is waiting for macOS to confirm capture ended before reopening the receiver. If that message never clears, quit and reopen Softscreen.
- **Android**: You can switch to another app or press **Back** to move Softscreen to the background while casting continues. Returning to Softscreen keeps the full **Cast** view (or any active prompt). If Android destroyed and recreated the interface in the background, reopening Softscreen reattaches in **Cast** mode showing the current status and **Stop** (or any active re-pairing or PIN prompt), with **Show Stats** and **Keep Screen Awake** accessible from the side panel. Allow notifications to see **Sharing Screen** and use its **Stop** action; if you deny notifications on Android 13 or newer, stop casting from Softscreen, from **Disconnect** on the receiver, or through Android's screen-sharing status control. Turning off the screen or revoking screen-capture permission also ends the cast.

## Casting from Chrome or Brave

Desktop Chrome and Brave can cast a tab, window, or screen directly to a Softscreen receiver without installing the app on the sending computer. Because each receiver generates its own private local certificate, you verify and trust it once in your sending browser profile.

### 1. Export the Receiver Certificate

1. On the receiver, select **Receive**, then open **Receiver** > **Browser Setup** > **Issuer Certificate** and select **Export Issuer**.
   - **Desktop**: Saves `Softscreen-issuer-<first 12 fingerprint digits>.pem` in your Downloads folder and displays its path.
   - **Android**: Export while idle, choose a destination in the system file picker, and save `Softscreen-issuer.pem`.
2. Copy only that exported `.pem` file to the sending computer (for example, over USB). Keep **Issuer Fingerprint (SHA-256)** handy under **Receiver** > **Browser Setup** > **Issuer Certificate**, along with the address on the **Receive** screen (or the full URL under **Browser Setup** > **Browser Link**).

### 2. Verify and Trust the Certificate in Chrome or Brave

Name the copied file `Softscreen-issuer.pem` (or substitute its filename) and compute its SHA-256 fingerprint from the folder containing the file.

**Linux or macOS**:

```sh
openssl x509 -in Softscreen-issuer.pem -noout -sha256 -fingerprint
```

**Windows (PowerShell)**:

```powershell
certutil -decode Softscreen-issuer.pem Softscreen-issuer.der
if ($LASTEXITCODE -ne 0) { throw 'Could not decode the issuer' }
(Get-FileHash .\Softscreen-issuer.der -Algorithm SHA256).Hash
```

Compare all 64 hexadecimal digits against **Issuer Fingerprint (SHA-256)** on the receiver, ignoring case and colons. **Continue only if every digit matches.**

Once verified:

1. Open `chrome://certificate-manager` in Chrome or `brave://certificate-manager` in Brave.
2. Under **Local certificates**, open **Custom**, then **Installed by you**.
3. Under **Trusted Certificates**, choose **Import** and select the verified `.pem` file.

The receiver's certificate is restricted to IP addresses and excludes all DNS names. Keep it in the browser's **Installed by you** list so trust stays scoped to that browser profile rather than your operating system's trust store. For a one-off session, create a separate local browser profile without signing in, import there, and delete the profile afterward.

To remove trust later, return to **Trusted Certificates** in the same profile, find **Softscreen receiver CA** (check its SHA-256 fingerprint if several have that name), delete it, confirm with **OK**, and close any open receiver tabs.

### 3. Open the Receiver and Share

1. With the receiving app in **Receive** mode, open the Chrome or Brave profile that trusts the receiver. Enter the receiver's `host:port` shown on the **Receive** screen, or open the full URL from **Receiver** > **Browser Setup** > **Browser Link**. Plain HTTP on that port redirects automatically to HTTPS. If the browser warns about the certificate, verify the URL and trust entry before continuing.
2. If prompted for a **Connection PIN**, enter the six digits shown on the receiver and click **Verify** (skipped when **Require PIN** is off).
3. Click **Share**, choose a tab, window, or screen in the browser picker, and confirm. Enable audio in the picker if the browser offers it for that source. Canceling the picker leaves the page ready to share again.
4. Once connected, sharing starts on the receiver automatically and the browser shows **Sharing.** or **Sharing without audio.** Expand **Show Stats** below **Stop** to view live stream statistics.
5. Click **Stop**, use the browser's stop-sharing control, or select **Disconnect** on the receiver to end the session.

## Connection Recovery and Re-Pairing

Each cast starts a fresh session. After an abrupt connection drop, the receiver holds the session for up to **30 seconds** while the sender pauses media and automatically tries to resume at the original address. Selecting **Disconnect** on the receiver ends the session immediately with no hold.

- **If the receiver moves to a different IP address**: Select **Disconnect** on the receiver (or wait for the 30-second hold to expire), then connect to the new address shown on the **Receive** screen. A receiver normally keeps its certificate across address changes; if the fingerprint ever changes, remove the old trust entry in your browser and import the new verified certificate.
- **If recovery cannot resume**:
  - **Softscreen app**: If the receiver stays unreachable until the 30-second timeout expires, Softscreen ends the cast and releases capture. If the receiver no longer knows the session, its identity changes, or pairing is interrupted, Softscreen shows **Connection Lost**, **Receiver Identity Changed**, or **Pairing Interrupted** with **Pair Again** and **Stop Cast** while keeping capture ready without sending media. If re-pairing fails due to a temporary network error or because the receiver is busy, Softscreen shows **Could Not Pair** so you can retry with **Pair Again** or stop with **Stop Cast**.
  - **Browser sender**: If resuming fails or access settings change before sharing starts, the page keeps any active capture ready and offers **Pair Again** (to reconnect and verify the PIN if needed) or **Stop Cast** (to stop capture and return to **Connect**).

## Layouts and Window Controls

### Switching Modes

Softscreen runs in one mode at a time. It opens in **Cast** by default and remembers your last mode. On Android, reopening an active cast still shows **Cast**. Entering **Cast** mode stops the receiver's local listener and network advertising.

- Switching from **Cast** to **Receive** during an active outgoing cast prompts for **Stop and Receive** or **Keep Casting**.
- Switching from **Receive** to **Cast** during an active incoming session prompts for **Disconnect and Cast** or **Keep Receiving**.

The confirmation dialog opens with no button focused, so pressing `Tab` focuses **Keep Casting** or **Keep Receiving** first. Press `Esc`, press **Back** on Android, or click/tap the dimmed area outside the dialog to dismiss it and keep your current mode. In a framed desktop window, header app controls stay disabled while the dialog is open, while moving the window and using window buttons remain available.

### Linux and Windows

Softscreen uses a clean, borderless window (minimum size 640x360). When not maximized or fullscreen, drag any edge or corner to resize it.

In **Receive** mode, you can switch between two layouts; **Cast** mode always uses the **Framed** window:

- **Framed** (default): Shows a compact header bar across the top of the window.
  - **Left side**: The **Cast** / **Receive** selector. In **Receive** mode, this is followed by four icon menus—**Receiver** (arrow into square), **Scale** (resize outline), **Orientation** (rotating rectangle, enabled during an active session), and **Options** (gear, containing **Playback**, **Show Stats**, and **Keep Screen Awake**)—plus the mute button and volume slider when audio is active. In **Cast** mode, it is followed by **Options** (gear, containing **Show Stats** and **Keep Screen Awake**). **Receiver** and **Options** stay open while you adjust settings.
  - **Right side**: **Copy Frame**, **Immersive** layout toggle, and **Fullscreen** toggle appear in **Receive** mode only; Minimize, Maximize, and Close buttons always appear.
  - **Window actions**: Drag empty space on the header bar to move the window, double-click it to maximize or restore, or right-click it to open the system window menu.
  - Switching from **Receive** to **Cast** while in **Immersive** layout or fullscreen automatically returns to the framed window (and saves **Framed** layout once the receiver yields).
- **Immersive** (**Receive** mode only): Hides the header bar without resizing the window so video fills the frame edge to edge (fullscreen always uses this layout). Switching to **Cast** returns to the framed window.
  - Move the pointer or press `Tab` to reveal a floating bottom bar holding the **Cast** / **Receive** selector, **Side Panel** (sliders), **Copy Frame**, **Framed Layout** (which also exits fullscreen), **Fullscreen**, and **Close**.
  - The side panel holds **Receiver**, **Scale**, **Orientation**, **Audio** (when available), **Playback**, and **Options**. Close it with the side-panel button, `Esc`, or by clicking outside the panel and bar.
  - The floating bar and mouse cursor automatically hide after 2 seconds of inactivity unless the pointer is over the bar, a control has keyboard focus, or a menu, confirmation dialog, or side panel is open.
  - To move an Immersive window on Linux, use your desktop's window-move shortcut (such as `Super+drag` on GNOME). On Windows, switch to **Framed** layout and drag the header bar.

### macOS

Softscreen uses the standard macOS window frame with an integrated header bar (minimum size 640x360):

- The standard macOS close, minimize, and zoom buttons appear on the left, followed by the **Cast** / **Receive** selector, then **Receiver**, **Scale**, **Orientation**, **Options**, and audio controls in **Receive** mode, or **Options** in **Cast** mode. **Copy Frame** and **Fullscreen** sit on the right in **Receive** mode only.
- Drag empty space in the header bar to move the window. Double-clicking empty space follows your macOS **Double-click a window's title bar to** setting (**Fill**, **Zoom**, **Minimize**, or **Do Nothing**).
- Entering fullscreen in **Receive** mode (`F11` or the fullscreen button) switches to the auto-hiding floating bottom bar (with **Cast** / **Receive**, **Side Panel**, **Copy Frame**, **Exit Fullscreen**, and **Close**) and slide-out side panel. Moving the pointer to the top edge of the screen reveals the standard macOS title and menu bar. Switching to **Cast** from fullscreen automatically exits fullscreen and returns to the framed header bar.

### Android

Softscreen always runs fullscreen with the Android status and navigation bars hidden:

- Tap anywhere on the screen in **Receive** mode to reveal the floating bottom bar. The bar keeps **Cast** / **Receive** in the same position in both modes, keeps the **Side Panel** button in both modes, and shows **Copy Frame** in **Receive** mode only.
- In **Receive** mode, the side panel holds all receiver controls (**Receiver**, **Scale**, **Orientation**, **Audio**, **Playback**, and **Options**); in **Cast** mode, it holds **Options** (**Show Stats** and **Keep Screen Awake**). Close the panel with its bar button, **Back**, or by tapping outside the panel and bar.
- The bottom bar hides automatically after 2 seconds of inactivity in **Receive** mode (unless the side panel, a menu, or a confirmation dialog is open), and stays visible in **Cast** mode.
- Pressing **Back** closes a confirmation dialog or the side panel first. During an active outgoing cast, it moves Softscreen to the background so sharing continues. Otherwise, it exits Softscreen without changing the selected mode.

## Scaling, Zoom, and Pan

Choose how the picture fits the window from the **Scale** menu (or the **Scale** section in the side panel):

| Mode | Behavior | Zoom | Pan |
| --- | --- | --- | --- |
| **Fit** (default) | Fits the entire picture inside the window, adding black bars if aspect ratios differ | Smooth, 100%–800% | When zoomed past the window edge |
| **Fill** | Fills the entire window, cropping any overflow | Smooth, 100%–800% | Along any cropped edge |
| **Stretch** | Stretches width and height independently to fill the window | No | No |
| **Integer** | Scales by the largest whole-number multiple (1x, 2x, 3x, ...) that fits, or shows 1x cropped if the video is larger than the window | Whole-number steps, up to 8x the base multiple | Along any overflowing edge |
| **1:1** | Maps each video pixel to one physical display pixel | No | Along any overflowing edge |

If a shared screen exceeds the largest video dimension the receiver's graphics device can display, both the Softscreen app and the browser sender automatically scale it down while keeping its proportions. Smaller shares keep their capture resolution.

### Zooming and Panning Controls

- **Desktop**: Scroll with the mouse wheel or touchpad over the picture to zoom toward the pointer, use the [keyboard shortcuts](#keyboard-shortcuts) to zoom around the center, and click and drag the picture to pan.
- **Android**: Pinch with two fingers to zoom, and drag with one finger to pan whenever the picture extends past the screen edge.

Panning always stops at the edges of the video.

### Resetting and Resizing

- While zoomed in, the **Scale** menu shows your current zoom level (for example, **Fill 250%** or **Integer 3x**) along with a **Reset Zoom** button. You can also press `Ctrl+0` (`Cmd+0` on macOS) to reset zoom and pan.
- Switching scaling mode, orientation, or starting a new session resets zoom and pan. Zoom and pan are not saved when you quit.
- When you resize the window, **Fit** and **Fill** keep your relative zoom percentage, while **Integer** keeps its exact whole-number multiple (unless the window grows large enough to fit an even larger whole multiple).

## Rotation and Flipping

During an active receiving session, open **Orientation** in the header bar or side panel to:

- Rotate the picture **0°**, **90°**, **180°**, or **270°** clockwise.
- Toggle **Flip Horizontal** (mirror left/right) and **Flip Vertical** (flip top/bottom). Flips can be combined and are applied after rotation.

Softscreen saves your orientation preferences automatically.

## Copying a Frame

Click the **Copy** button (or press `Ctrl+C`, or `Cmd+C` on macOS) to copy the current video frame to your clipboard as an image:

- The copied image is saved at the stream's full resolution with your rotation and flip settings applied (width and height are swapped at 90° and 270°).
- UI controls, scaling, zoom, pan, and black bars are excluded.
- When text is selected in the app, `Ctrl+C` (`Cmd+C` on macOS) copies the selected text instead of the current frame.
- Once copied, the button briefly displays a checkmark (and reveals the floating bottom bar if it was hidden).
- **Linux note**: Frame copying requires a Wayland desktop and is unavailable on X11. On Wayland, you can switch windows and paste right away as long as Softscreen remains running while it prepares and serves the image.

## Audio and Playback Modes

When a sender includes playback audio, use the speaker button to mute or unmute and the slider to adjust playback volume on the receiver. Softscreen saves your mute state and volume level automatically.

Choose a **Playback** mode under **Options** in the header bar (or under **Playback** in the side panel). You can switch modes live during a cast—video timing and audio buffering adjust smoothly as playback continues:

| Mode | Behavior | Best for |
| --- | --- | --- |
| **Fast** | Plays video immediately without waiting for audio (audio can trail the picture slightly) | Games and interactive desktop use |
| **Balanced** (default) | Delays video just enough to stay in sync with audio | Everyday screen sharing |
| **Smooth** | Buffers at least 200 ms of audio and delays video to match, absorbing brief network stalls at the cost of extra latency | Movies and video playback |

## Keeping the Screen Awake

**Keep Screen Awake** is turned on by default under **Options** in both **Cast** and **Receive** modes (the gear icon in the header bar, or in the side panel in Immersive/fullscreen **Receive** mode and on Android). While enabled, Softscreen prevents your display from dimming or sleeping while the app is running (on Android, while Softscreen is in the foreground).

Turn off **Keep Screen Awake** under **Options** to allow normal screen blanking and display sleep.

## Performance Stats Overlay

**Show Stats** uses a single saved preference across **Cast** and **Receive** modes in the Softscreen app: toggle it under **Options** in either mode (the gear icon in the header bar, or in the side panel in Immersive/fullscreen **Receive** mode and on Android).

### Receiver Overlay

When video is streaming on the receiver, the overlay displays in the top-left corner:

- **Stream summary**: Decoded pixel format (`I420` or `NV12`), resolution, and measured presentation rate (`fps presented`).
- **Timing table**: Average (`avg`), 99th percentile (`99%`), and maximum (`max`) times in milliseconds over the last 5 seconds (updated once per second):
  - **Local Playback**: Processing and buffering time on the receiving device, measured from when a complete encoded frame arrives after RTP depayloading until Softscreen hands the rendered frame to the display (excluding network transit, jitter buffering, and display scanout). Click **Local Playback** to expand its two stages: **Prepare** and **Render**. In **Balanced** and **Smooth** modes, **Local Playback** includes any intentional wait to align video with audio output; in **Fast** mode it never does.
  - **Frame Time**: Time between consecutive displayed frames.
- **Audio** *(shown when audio is active or unavailable)*: Current buffer depth in milliseconds and buffer underrun count. Click **Audio** to expand **Volume** and **Mute** status rows.
- **Transport summary**: **Media Received** (total RTP payload and current bitrate), **Video Stream**, and **Audio Stream** (when active), naming the negotiated codec and reporting cumulative lost packets and jitter when available.
- **Live graphs**: Rolling 5-second plots for **Local Playback** and **Frame Time** (in a short window, the **Frame Time** graph hides automatically so all rows and the **Local Playback** graph fit).

### Sender Stats

- **Softscreen app**: While casting, **Show Stats** puts the stats panel to the right of the cast card if there is room, or below it otherwise. If the window is too short, the card and panel scroll together. The panel shows `-` until the first reading arrives. It reports **Media Sent**, **Encoded Video** (measured encoded resolution and frame rate), **Video Stream**, **Audio Stream** (when active), and **Network RTT** (when measured).
- **Browser sender**: A separate **Show Stats** disclosure below **Stop** appears once connected (resets on page reload and is independent of the app preference) and displays the same sender labels from sampled browser WebRTC reports.

**Media Sent** and **Media Received** accumulate across automatic reconnects within the same cast and reset if **Pair Again** starts a new session. **Media Sent** can be higher than **Media Received** when packets are lost on the network.

## Keyboard Shortcuts

| Linux & Windows | macOS | Action |
| --- | --- | --- |
| `F11` | `F11` | Toggle fullscreen *(desktop **Receive** mode only)* |
| `Esc` | `Esc` | Close an open menu, dismiss a confirmation dialog, close the side panel, or exit fullscreen |
| `Tab` / `Shift+Tab` | `Tab` / `Shift+Tab` | Move focus between controls in Framed and Immersive **Receive** mode as well as **Cast** mode (and reveal the floating bottom bar in Immersive/fullscreen **Receive** mode) |
| Arrow keys | Arrow keys | Move focus between controls, navigate open menus, or adjust the volume slider when focused |
| `Enter` or `Space` | `Enter` or `Space` | Activate the focused control |
| `Ctrl+C` | `Cmd+C` | Copy the current video frame (or selected text when text is selected) |
| `Ctrl+V` | `Cmd+V` | Paste into an active text field (such as **Receiver Address** or **Connection PIN**) |
| `Ctrl+=` or `Ctrl++` | `Cmd+=` or `Cmd++` | Zoom in around the center of the video |
| `Ctrl+-` | `Cmd+-` | Zoom out around the center of the video |
| `Ctrl+0` | `Cmd+0` | Reset zoom and pan |

On Android with a connected hardware keyboard, all shortcuts above except `F11` are supported (`Esc`, `Tab` / `Shift+Tab`, arrow keys, `Enter`/`Space`, `Ctrl+C`, `Ctrl+V`, `Ctrl+=`/`Ctrl++`, `Ctrl+-`, and `Ctrl+0`).

## Configuration File

Softscreen saves your preferences automatically. It keeps values you set in the app or in `config.toml`, even when you change a setting back to its default. Missing settings use the defaults listed below. The file location depends on your platform.

- **Linux**: `$XDG_CONFIG_HOME/softscreen/config.toml` (when `XDG_CONFIG_HOME` is an absolute path), otherwise `~/.config/softscreen/config.toml`
- **Windows**: `%APPDATA%\Softscreen\config.toml`
- **macOS**: `~/Library/Application Support/dev.petris.softscreen/config.toml`
- **Android**: `config.toml` in the app's private files directory

### Customizing the Receiver Name

To customize the name shown on the **Receive** screen and in **Nearby Receivers**, close Softscreen, add the following line at the very top of `config.toml` (before any `[section]` headers), and relaunch the app:

```toml
receiver_name = "Living Room TV"
```

Remove the line and relaunch to use your system's default device name again.

### Settings Reference

| Key | Default | Description |
| --- | --- | --- |
| `receiver_name` | *(omitted)* | Custom receiver display name (defaults to the system device name) |
| `role` | `"cast"` | Last used mode, either `"cast"` or `"receive"` |
| `orientation` | `rotation = "0"`, flips `false` | Saved `[orientation]` table (`rotation`: `"0"`, `"90"`, `"180"`, or `"270"`; `flip_horizontal` and `flip_vertical` booleans) |
| `scale` | `"fit"` | Scaling mode: `"fit"`, `"fill"`, `"stretch"`, `"integer"`, or `"native"` (`1:1`) |
| `layout` | `"framed"` | Window layout in **Receive** mode on Linux and Windows: `"framed"` or `"immersive"` (switches to `"framed"` when entering **Cast**) |
| `playback` | `"balanced"` | Playback mode: `"fast"`, `"balanced"`, or `"smooth"` |
| `window_size` | *(omitted)* | Saved `[width, height]` in logical pixels (recorded on exit when not maximized or fullscreen) |
| `stats` | `false` | Show live statistics (**Show Stats**, shared across **Cast** and **Receive**) |
| `muted` | `false` | Mute playback audio on the receiver |
| `volume` | `1.0` | Receiver playback volume from `0.0` to `1.0` |
| `breakdown` | `false` | Expand the **Prepare** and **Render** breakdown under **Local Playback** in the stats overlay |
| `audio_breakdown` | `false` | Expand the **Volume** and **Mute** rows under **Audio** in the stats overlay |
| `inhibit` | `true` | Prevent screen blanking while Softscreen runs (**Keep Screen Awake**) |
| `require_pin` | `true` | Require senders to verify the six-digit **Connection PIN** |
| `saved_pin` | *(omitted)* | Six-digit PIN string saved across restarts when **Keep This PIN** is enabled |

If `config.toml` cannot be parsed due to a syntax error, Softscreen falls back to default settings.
