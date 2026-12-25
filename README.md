# DeXDesk

**Wireless Samsung DeX on your Windows laptop, with the laptop's mouse and keyboard.**

DeXDesk is a small, portable Rust application: open one EXE, connect your Galaxy,
and use DeX inside a clean window. One settings icon keeps everything else out
of the way.

[Download DeXDesk for Windows x64](https://github.com/adirh3/DeXDesk/releases/latest/download/DeXDesk.exe)
&middot; [Download for Windows ARM64](https://github.com/adirh3/DeXDesk/releases/latest/download/DeXDesk-arm64.exe)
&middot; [All releases](https://github.com/adirh3/DeXDesk/releases)
&middot; [Report an issue](https://github.com/adirh3/DeXDesk/issues)

## What it does

- Receives wireless DeX directly over Wi-Fi Direct / Miracast.
- Routes input only while DeXDesk is active and the pointer is over the picture.
- Supports clicking, typing, long-press right-click, and continuous wheel scrolling.
- Decodes H.264 with Windows Media Foundation and presents it with Direct3D 11.
- Offers quality targets, scroll speed, always-on-top, actual FPS, and diagnostics.
- Runs without installation, administrator access, phone apps, USB debugging,
  .NET, a browser engine, or a bundled FFmpeg process.

**Compatibility:** Connecting and reconnecting with a PC-hosted group has
been verified on Windows x64 with Intel Wi-Fi 7 BE201. Earlier builds also
connected a Galaxy Fold7 running Android 17 to an x64 PC and a Galaxy S22
Ultra to a Snapdragon X Elite PC (Qualcomm FastConnect 7800). Compatibility
depends on the phone, Wi-Fi adapter, driver and Windows version.

## Connect in three steps

1. Close Windows Wireless Display or any other Miracast receiver, then open
   the DeXDesk EXE for your PC's architecture.
2. Keep the laptop's Wi-Fi enabled, even if its internet connection uses Ethernet.
3. On the phone, open **Quick settings > DeX > TV or monitor**, then select the
   computer name shown on the welcome screen.

Click the picture to use DeX. Input stays scoped to the picture; moving the
pointer away stops forwarding input without changing which window is active.
Windows manages activation normally, so hovering over DeXDesk won't switch
you away from another app. Windows-key shortcuts and Alt+Tab remain local;
**Ctrl+Alt+Esc** immediately releases input.

Video starts independently of keyboard and mouse setup. If the phone opens
its input port late, DeXDesk retries the connection while showing the picture.
If input is unavailable or lost, the window says **View only** and video
continues as long as the phone keeps sending it. Reconnect to restore input.

The settings icon opens quality, scroll speed, always-on-top, connection
controls and diagnostics. Quality changes apply on the next connection.

### Connecting and reconnecting

When Windows delivers a request, the welcome screen and title bar show
**Connecting to your Galaxy** and then the phone's name when available.
Use **Cancel connection** during setup or **Retry receiver** after a startup
error. No separate Wi-Fi Direct pairing step is needed.

By default, **x64** starts a Wi-Fi Direct group on the PC and advertises
only that group. Advertising a standalone device as well can cause the phone
to request an old group that Windows no longer recognizes. **ARM64** starts
with Windows and the phone negotiating who hosts the link, for compatibility
with Qualcomm FastConnect. In this mode DeXDesk asks Windows to keep listening
even when another app is in front.

If the phone times out while DeXDesk stays on **Ready to connect**, use
**Settings → Switch mode** while idle. This restarts the receiver using the
other method. If you see **Ready to retry**, reopen **DeX > TV or monitor**
on your Galaxy, wait for the PC to appear, then select it again. DeXDesk
can also switch automatically on discovery errors or if hosting is
unsupported. It remembers the last mode that established a Wi-Fi Direct
link, not the network or phone identity. It does not change your Wi-Fi settings.

DeXDesk pauses discovery during a cast. If the phone disconnects, it
releases the old group and starts a fresh receiver. Wait for **Ready to
connect** before reconnecting. If Windows stops the receiver while idle,
DeXDesk retries a limited number of times before offering **Retry receiver**.

During playback, DeXDesk requests streaming priority only on the Wi-Fi Direct
interface and can request a fresh picture after packet loss. A quiet desktop
doesn't end the cast. If Windows reports that the link is gone, DeXDesk
returns to listening even if the phone never sent a disconnect message.

## Requirements and limits

| Requirement | Details |
|---|---|
| Laptop | Windows 10/11 x64 or Windows 11 ARM64, Wi-Fi Direct-capable adapter and driver |
| Video | Windows Media Foundation H.264 decoder and Direct3D 11 |
| Phone | A Galaxy device supporting **wireless DeX** |
| Windows N | The Windows Media Feature Pack may be required |

### Quality and frame rate

The verified live stream is **1920 x 1080 at approximately 30 decoded FPS**.
The tested phone selects 30 FPS even when 1080p60 or 720p60 is offered. A
**target** is not a guaranteed or forced frame rate; DeXDesk reports the actual
selection and decoding rate. It does not manufacture duplicate frames.

### Input is intentionally scoped

Input is released when the pointer leaves the picture, the app loses activation,
settings open, the phone disconnects, or the app closes. There is no global
keyboard or mouse capture.

The tested phone does not accept a native HID mouse. DeXDesk uses a negotiated
GENERIC pointer and native HID keyboard instead. Right-click is an approximately
720 ms long-press, and wheel input becomes a continuous touch-scroll gesture.
These translations can behave differently from a physical mouse in some apps.

### Not implemented

Audio, clipboard synchronization, USB transport, and file transfer are not
implemented in this release.

The EXE is unsigned. Windows may display an unknown-publisher or reputation
warning. Do not disable antivirus, firewall, or other Windows security controls.

The Windows Miracast advertisement entry point used by this project is
**undocumented**. It is resolved at runtime, errors are shown, and a Windows
update may change its availability. This is not a guarantee of compatibility
with every Miracast source.

## Troubleshooting

| Symptom | What to check |
|---|---|
| PC is not listed | Enable Wi-Fi, close other receivers, and check Wi-Fi Direct driver support. Use **Retry receiver** if DeXDesk reports a startup error. |
| PC is listed but the screen stays on **Ready to connect** | Check **Settings → Diagnostics** for an incoming Wi-Fi Direct request. If none was logged for that attempt, Windows did not notify DeXDesk. Use **Settings → Switch mode**, then reopen the DeX display list. |
| Another receiver is using the PC | Close Windows Wireless Display and any previous DeXDesk instance |
| PC is listed but pairing fails (`0x80070288`) | Wait for **Ready to retry**, then select the PC again. The previous invitation cannot be reused. |
| Cast connects without a picture | End the cast on the Galaxy and try again. Open **Settings → Diagnostics** for the connection stage and any decoder errors. |
| Picture works but input does not | Check for **View only** in the title bar. Otherwise, click the actual picture and keep the pointer over it. |
| Picture freezes or stays blank | **Settings → Diagnostics** shows how far setup got and, when the session ends, packet counts and how many pictures reached the screen. Check Windows' System log for wireless adapter resets at the same time. |
| Picture is not sharp | Select the 1080p target and reconnect; the phone still controls the negotiated mode |
| Frame rate remains 30 FPS | Check the actual selection in settings; choosing a 60 FPS target cannot force the sender |
| Decoder is unavailable | Check that the Windows Media Feature Pack is installed on Windows N |

Local settings and bounded diagnostic logs are stored in
`%LOCALAPPDATA%\DeXDesk`. Diagnostics can contain connection addresses and device
names. **Redact logs, screenshots, and captures before sharing them publicly.**
Never include phone content, credentials, serial numbers, or personal paths in
an issue.

## Build from source

Install [Rust through rustup](https://www.rust-lang.org/tools/install) and run
these commands from the repository root in PowerShell:

```powershell
rustup toolchain install 1.99.1-x86_64-pc-windows-gnu --profile minimal
.\build.ps1 -Test
```

The resulting portable executable is **`dist\DeXDesk.exe`**. Use
`-OutputDirectory .\dist\preview` to build alongside a running copy. The build uses a
locked dependency graph and the GNU Rust toolchain, so a system-wide Visual
Studio installation is not required.

The packaging step embeds the Windows manifest, icon, version, and license
notices through native Windows APIs. Source paths are remapped for application
code and dependencies so release binaries do not disclose the builder's local
checkout path. Packaging fails if checkout, home, Cargo-home, or ARM64
llvm-mingw paths remain in UTF-8 or UTF-16 binary strings. Environment changes
are process-local and restored when it finishes.

### Windows on ARM (ARM64)

On an ARM64 PC, build a native ARM64 EXE with the `aarch64-pc-windows-gnullvm`
toolchain. It links with clang/lld from
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw/releases): extract the
`ucrt-aarch64` release into `.tools\` (or put its `bin` folder on `PATH`).

```powershell
rustup toolchain install 1.99.1-aarch64-pc-windows-gnullvm --profile minimal
.\build.ps1 -Architecture arm64 -Test
```

libunwind is linked statically, so the EXE needs no runtime DLLs beyond those
supplied by Windows.
Release builds use llvm-mingw 20261117 and embed its
[MinGW-w64 runtime notice](licenses/MinGW-w64-runtime.txt).

### Developer checks

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu test --locked
cargo +1.99.1-x86_64-pc-windows-gnu fmt --all -- --check
cargo +1.99.1-x86_64-pc-windows-gnu clippy --locked --all-targets -- -D warnings
```

Install the `rustfmt` and `clippy` rustup components if needed. The
`media_check` developer binary accepts a **generated** H.264 MPEG-TS clip to
exercise the actual Windows decoder and presenter:

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu run --locked --bin media_check -- .\test-clip.ts
```

`DeXDesk.exe --preview` opens the UI without advertising a receiver;
`--smoke-ui` opens that preview and closes it automatically. Neither option is
needed for normal use.

## Architecture

| Module | Responsibility |
|---|---|
| `ui` | Win32 welcome screen, settings, pointer-scoped input, safe shutdown |
| `advertise` | Wi-Fi Direct discovery and Windows Miracast provider lifecycle |
| `wlan` | Wi-Fi Direct group health and session-scoped streaming priority |
| `receiver` | Connection ownership, RTSP negotiation, RTP and UIBC workers |
| `protocol` | Bounded framing, negotiated modes, packet encoding and reordering |
| `transport_stream` | MPEG-TS / H.264 PES reassembly and loss boundaries |
| `media` | Thread-owned Media Foundation decoder and Direct3D presentation |
| `input` | Cancellable long-press and continuous-scroll gestures |
| `settings` / `runtime` | Validated preferences, shared state and bounded local logs |

One application owns the complete session and one UIBC connection. Video uses
bounded packet reordering and rate-limited keyframe recovery. COM and graphics
objects remain on their owning thread. See [AGENTS.md](AGENTS.md) for contributor
and coding-agent guidance.

## License and attribution

DeXDesk is [MIT licensed](LICENSE). Third-party notices are included in
[THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) and embedded in the packaged
EXE. Windows components are supplied by Windows and are not redistributed here.

This is an independent project, not affiliated with or endorsed by Samsung or
Microsoft. Samsung, Galaxy, and DeX are trademarks of their respective owners.
