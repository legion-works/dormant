# Installation

## Prerequisites

- Linux (x86_64 or aarch64) with a desktop environment (X11 or Wayland),
  macOS (arm64 or x86_64) — see [macOS (M1)](#macos-m1) below for the
  macOS-specific install path — **or** Windows 10/11 x86_64, with the caveats
  in [Windows](#windows) below
- Rust 1.88+ (MSRV) if installing from source
- Build dependencies for the full daemon (Linux only — macOS needs nothing
  beyond Xcode Command Line Tools): `sudo apt install libudev-dev libwayland-dev libmpv-dev libpipewire-0.3-dev pkg-config`
- On Arch Linux, install the toolchain and equivalent dependencies with
  `sudo pacman -S base-devel rust systemd-libs pipewire wayland mpv pkgconf`;
  `systemd-libs` supplies libudev.
- If `pkg-config` cannot find `libudev`, set `PKG_CONFIG_PATH=/usr/lib/pkgconfig`

### Render backend

The daemon's software render backend (`render_black`, `render_screensaver` ladder stages)
is off by default. The full Linux build below enables it. For a smaller build, omit
`render` and its `libwayland-dev` / `libmpv-dev` dependencies.

- **Build:** add `--features render` — `cargo build --release --features render`
- **Dependencies:** `libwayland-dev`, `libmpv-dev`, and `pkg-config`
- Without the feature, configs using render stages are rejected at startup with
  `E_RENDER_UNAVAILABLE`; the daemon, CLI, and non-render sensors/displays still
  build and run normally.

## Homebrew

The Legion Works tap publishes one formula per binary for macOS and Linuxbrew.
Formulas are versioned with each release.

```bash
brew install legion-works/tap/dormantd
brew install legion-works/tap/dormantctl
brew install legion-works/tap/dormant-tray
```

## Arch Linux (AUR)

`dormant-bin` installs pre-built x86_64 release binaries and the systemd user
units under `/usr/lib/systemd/user/`.

```bash
yay -S dormant-bin
```

## From source

The commands below are for Linux. Install Node.js and npm to build the embedded web UI.

```bash
git clone https://github.com/legion-works/dormant.git
cd dormant
sudo apt install libudev-dev libwayland-dev libmpv-dev libpipewire-0.3-dev pkg-config
(cd crates/dormant-web/webui && npm ci && npm run build)
cargo build --release --features web-ui,render
install -Dm755 target/release/dormantd ~/.local/bin/dormantd
install -Dm755 target/release/dormantctl ~/.local/bin/dormantctl
```

On Arch Linux, replace the `apt install` line with
`sudo pacman -S base-devel rust systemd-libs pipewire wayland mpv pkgconf`;
`systemd-libs` supplies libudev.
The AUR package [`dormant-bin`](#arch-linux-aur) installs release binaries;
use the source-build steps here when you need to compile locally.

Binaries land in `~/.local/bin/` — make sure this is on your `PATH`.

### Tray applet

On Linux, `dormant-tray` is a KDE `StatusNotifierItem` applet. On macOS, it
is a native `NSStatusItem` menu-bar item. Both provide status, pause/resume,
and blank/wake controls through the daemon's Unix socket.

![The dormant tray applet: status tooltip and pause/blank/wake menu](images/tray.png)

```bash
install -Dm755 target/release/dormant-tray ~/.local/bin/dormant-tray
```

See [Tray autostart](#tray-autostart) below to run it on every login.

For shared-display global switching, add a `[keymap]` section to your config:

```toml
[keymap]
claim_hotkey = "Meta+F12"
```

The tray registers the accelerator only when exactly one switch-capable
display is configured; see [Multi-machine KVM switching](./multi-machine.md).
Tray icon states
are Normal (all displays active), Attention (a display is in a non-active
phase), Paused, Failure (a blank or wake command failed), and Unreachable (the
daemon IPC socket is down). Failure outranks Paused; details are in
[Failure notifications](./failure-notifications.md).

## From release

The cargo-dist pipeline publishes shell installers and tarballs for every binary. These URLs always resolve to the newest release; substitute `download/vX.Y.Z` for a specific one. Install on Linux x86_64 or aarch64:

> **Linux prebuilt binaries need glibc 2.39 or newer** (Ubuntu 24.04, Debian 13, Fedora 40 and later). They are built on Ubuntu 24.04 because active wear sampling links against PipeWire 1.0 headers, which Ubuntu 22.04 does not ship.
>
> They also need PipeWire's client library present at runtime: `sudo apt install libpipewire-0.3-0` on Debian and Ubuntu, or `pipewire` on Fedora and Arch. Without it the daemon exits immediately with `error while loading shared libraries: libpipewire-0.3.so.0`. This is the only extra runtime package — the release binaries are built without the render backend, so they do not link libmpv.
>
> On an older distribution, [build from source](#from-source) to compile against your system libraries. The AUR package also uses the prebuilt release binaries. Check your glibc with `ldd --version`.

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/legion-works/dormant/releases/latest/download/dormantd-installer.sh | sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/legion-works/dormant/releases/latest/download/dormantctl-installer.sh | sh
```

`dormant-tray-installer.sh` is also available in the same directory. Checksums are published alongside every artifact; verify with:

```bash
sha256sum -c dormantd-x86_64-unknown-linux-gnu.tar.xz.sha256
sha256sum -c dormantctl-x86_64-unknown-linux-gnu.tar.xz.sha256
```

## Systemd user unit

dormant runs as a user service — it does not need root. The unit file
(`app-dormant.service`) is in the release tarball (under
`dormantd-<triple>/app-dormant.service`) and in the source tree at
`crates/dormantd/systemd/app-dormant.service`.

The AUR package installs the unit under `/usr/lib/systemd/user/` already. Use
the manual paths below for source builds and release tarballs.

Install it:

```bash
mkdir -p ~/.config/systemd/user

# From source:
cp crates/dormantd/systemd/app-dormant.service ~/.config/systemd/user/

# From a release tarball:
tar -xf dormantd-x86_64-unknown-linux-gnu.tar.xz \
    dormantd-x86_64-unknown-linux-gnu/app-dormant.service
mv dormantd-x86_64-unknown-linux-gnu/app-dormant.service \
    ~/.config/systemd/user/app-dormant.service

# Then enable and start:
systemctl --user daemon-reload
systemctl --user enable --now app-dormant.service
```

The unit starts only when the systemd user manager has `WAYLAND_DISPLAY` or
`DISPLAY` in its environment. The desktop session sets these variables when it
starts. If you run `systemctl --user enable --now` from SSH or from a text
console before you log in to the desktop, systemd enables the unit but does not
start it. The daemon then starts with the desktop session. Without this
condition, a daemon started before the desktop cannot draw its render stages,
cannot read keyboard and mouse idle time, and cannot run hooks that need the
compositor, until it restarts.

Check status:

```bash
systemctl --user status app-dormant.service
journalctl --user -u app-dormant.service -f
```

### Upgrading from dormant.service (dormant ≤0.11)

The unit was renamed to `app-dormant.service` because KDE's portal casting
identity lookup requires the `app-<ApplicationID>-…` systemd unit convention.
On an existing installation, migrate it explicitly:

```bash
systemctl --user disable --now dormant.service
cp crates/dormantd/systemd/app-dormant.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now app-dormant.service
```

The old `dormant.service` name continues to run the daemon if retained, but
portal casting indicators may remain unnamed under that unit name.

### Portal casting identity

The daemon release archive also contains `dormant.desktop`. Install it in the
user application directory so KDE and other portal backends can resolve the
daemon's display name when presenting an active wear-sampling session:

```bash
mkdir -p ~/.local/share/applications

# From source:
install -Dm644 crates/dormantd/share/dormant.desktop \
    ~/.local/share/applications/dormant.desktop

# From a release tarball:
tar -xf dormantd-x86_64-unknown-linux-gnu.tar.xz \
    dormantd-x86_64-unknown-linux-gnu/dormant.desktop
install -Dm644 dormantd-x86_64-unknown-linux-gnu/dormant.desktop \
    ~/.local/share/applications/dormant.desktop
```

The entry is marked `NoDisplay=true`; it is identity metadata, not a launcher
or an autostart entry. Refresh the desktop application database or log in
again if the portal backend cached the old application list.

The `app-dormant.service` name supplies the systemd application-unit identity;
the desktop entry supplies its display name and icon. Both are required for
portal casting indicators to show `dormant` consistently.

The unit runs as `Type=notify`, restarts on failure, and uses a 150-second engine-liveness watchdog. Reload with `systemctl --user reload app-dormant.service`. To stop:

```bash
systemctl --user stop app-dormant.service
```

When upgrading from a unit that used `Type=simple`, install the new
`dormantd` binary before copying or reloading the new unit. Then run
`systemctl --user daemon-reload` and `systemctl --user restart app-dormant.service`.
See [Watchdog + last-known-good rollback](./watchdog-rollback.md).

## Windows

Windows support is newer than the Linux and macOS paths and narrower on
purpose. Everything below is what the daemon actually does today, including
what it does not do. There are no Windows release binaries; build from source
using the setup script below. Windows has not yet been verified on hardware.

### What works

- **Blanking via DDC/CI.** `ddcci` is backed by `ddc-winapi`'s Monitor
  Configuration API. This is the same audio-safe VCP `0xD6` mechanism the
  Linux setup relies on: the monitor blanks its own panel and the OS output
  stays up, so audio survives.
- **Sensors.** MQTT, Home Assistant WebSocket, and USB-serial mmWave radar all
  work; serial ports are named `COM3` rather than `/dev/ttyUSB0`.
- **The daemon, CLI, and Web UI**, including config apply and reload.
- **Samsung IP Control tokens survive a restart.** The daemon saves these
  tokens to `samsung-ip-tokens.json` in the state directory.
- **User-activity inhibition**, via `GetLastInputInfo`. `idle_source = "auto"`
  selects it; `"windows"` forces it.
- **Logon task.** The setup script can register an interactive task that starts the daemon at logon and retries up to three times after failure.

### What is absent

- **No tray applet.** `dormant-tray` has Linux and macOS backends only. The Web
  UI provides status and display controls, but no tray icon or global hotkeys.
- **No USB doctor probe.** The daemon can read the USB-serial sensor, but
  `dormantctl doctor usb` only probes ports on Linux and macOS.
- **No Wayland render stages.** Windows does not support `render_black` or `render_screensaver`. A ladder can use hardware stages with a supported controller.
- **No `kwin-dpms` or `macos-*` controllers,** and deliberately no
  `SC_MONITORPOWER` equivalent. A DPMS-style blank tears down the output and
  takes the audio device with it, which is the one thing this project exists to
  avoid. Shipping no local fallback is better than shipping one that breaks the
  guarantee.
- **No Windows service.** The logon task runs in the interactive desktop session for DDC/CI access.
- **No wedged-daemon watchdog.** The `WATCHDOG=1` engine-liveness ping is
  systemd-only, exactly as on macOS. Crash-loop detection and last-known-good
  rollback still work — they count process starts from dormant's own state
  files, not from a supervisor.

The available controllers are exactly `command`, `ddcci`, `ha-passthrough`, and
`samsung-tizen`. Config validation rejects anything else, so a Linux config
copied across fails at startup rather than silently doing nothing.

### Paths

Windows does not use XDG layout:

| | |
|---|---|
| Config | `%APPDATA%\dormant\config.toml` |
| Credentials | `%APPDATA%\dormant\credentials.toml` |
| State (wear ledgers, last-known-good) | `%LOCALAPPDATA%\dormant\state\` |
| IPC | Local named pipe `\\.\pipe\dormant-<username>` with a protected access list for the current user. |

`%XDG_CONFIG_HOME%` is honoured first if you set it, then `%APPDATA%`, then
`%PROGRAMDATA%` — first existing file wins. There is no `chmod 600` step: the
credentials-permission check is a Unix mode check and does not apply.

### Setup script

`scripts\windows-setup.ps1` does the build, install, config bootstrap, and a
smoke test in one pass. It is the fastest way to a working install and the
easiest way to report a problem, since it prints a pass/fail summary:

```powershell
git clone git@github.com:legion-works/dormant.git
cd dormant
.\scripts\windows-setup.ps1
```

It never overwrites an existing config, and `-SkipBuild` re-tests an existing
install without recompiling. The blank/wake step is consent-gated and arms an
independent wake process first, so a display cannot be left dark even if the
script is interrupted. Add `-RegisterLogonTask` to have the daemon start at
logon. Add `-WithWebUi` to build the dashboard. This option requires Node.js and npm.

Prerequisites are Rust (https://rustup.rs) and the Visual Studio Build Tools
"Desktop development with C++" workload for the MSVC linker; the script checks
for both and tells you what is missing.

### Running it manually

There is no installer and no service unit yet. Run the daemon from a terminal:

```powershell
dormantd.exe
```

It runs in the foreground and exits when the console closes.

To start the daemon at each logon, run the setup script with `-RegisterLogonTask`.
The task runs only in the user's session and has no execution time limit.
Do not run the daemon as a Windows service. Session 0 has no interactive desktop for DDC/CI monitor enumeration.

Only one daemon can run per user. A second start reports that another instance holds the lock. The daemon uses `LockFileEx` on `%LOCALAPPDATA%\dormant\dormant.lock` by default.

### Shell commands

The `command` controller runs through `cmd /C` on Windows, not `sh -c`. Write
`blank_command` and `wake_command` in cmd syntax:

```toml
[displays.monitor]
controllers = ["command"]
blank_command = "nircmd.exe monitor off"
wake_command = "nircmd.exe monitor on"
```

A config carrying POSIX shell text (`printf X >> file`, `test -e`, `&&`) will
not do what it says.

### Known limitation of idle detection

`GetLastInputInfo` reports input for the calling session only, and a
non-elevated process cannot see input directed at elevated windows. If you work
primarily in an elevated application, dormant may consider you idle while you
are typing. Raise `grace_period`, or rely on a presence sensor rather than
user activity, if that affects you.

## Configuration file location

dormant uses the first available config path in this order:

1. `--config` CLI flag
2. `$XDG_CONFIG_HOME/dormant/config.toml`, if `XDG_CONFIG_HOME` is set
3. The platform defaults: `~/.config/dormant/config.toml` on Linux, `~/Library/Application Support/dormant/config.toml` on macOS, or the [Windows paths](#paths) above. Linux and macOS then try `/etc/dormant/config.toml`.

Put MQTT credentials, Home Assistant tokens, and Samsung TV tokens in `credentials.toml` next to the config file.

On Linux and macOS, set the credentials file mode to `600`. This example uses the default Linux user path:

```bash
chmod 600 ~/.config/dormant/credentials.toml
```

## Tray autostart

### Linux (systemd)

Run `dormant-tray` on every graphical session with the provided user
unit — the same mechanism as the daemon. The unit file
(`dormant-tray.service`) ships in the release tarball under
`dormant-tray-<triple>/systemd/dormant-tray.service` and in the source
tree at `crates/dormant-tray/systemd/dormant-tray.service`.

```bash
mkdir -p ~/.config/systemd/user

# From source:
cp crates/dormant-tray/systemd/dormant-tray.service ~/.config/systemd/user/

# From a release tarball:
tar -xf dormant-tray-x86_64-unknown-linux-gnu.tar.xz \
    dormant-tray-x86_64-unknown-linux-gnu/systemd/dormant-tray.service
mv dormant-tray-x86_64-unknown-linux-gnu/systemd/dormant-tray.service \
    ~/.config/systemd/user/dormant-tray.service

# Then enable and start:
systemctl --user daemon-reload
systemctl --user enable --now dormant-tray
```

The unit uses `ExecStart=%h/.local/bin/dormant-tray`, so systemd expands
the path from your home directory at launch — no reliance on `PATH`. It
starts after `app-dormant.service` and restarts on failure. A plain XDG
`.desktop` autostart does not work here: the systemd autostart generator
resolves a relative `Exec=` against a minimal boot `PATH` that excludes
`~/.local/bin`, so no unit gets generated.

### macOS (launchd)

`dormantctl launchd install` writes both checked-in `LaunchAgent` plists to
`~/Library/LaunchAgents/`: `com.legionworks.dormant.plist` for the daemon and
`com.legionworks.dormant-tray.plist` for the tray. It does not bootstrap or
start either job. Start them immediately, without waiting for the next login:

```bash
dormantctl launchd install
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.legionworks.dormant.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.legionworks.dormant-tray.plist
```

The tray agent runs only in an Aqua session. It starts at login, restarts
after an unsuccessful exit, and throttles restarts to one per 10 seconds.
Its stdout and stderr logs are `~/Library/Logs/dormant/dormant-tray.log` and
`~/Library/Logs/dormant/dormant-tray.err.log`.

To remove the managed plist files, first boot out any loaded jobs, then run:

```bash
launchctl bootout gui/$(id -u)/com.legionworks.dormant
launchctl bootout gui/$(id -u)/com.legionworks.dormant-tray
dormantctl launchd uninstall
```

`dormantctl launchd uninstall` removes the two files only. It does not boot
out loaded jobs, so launchd retains their last-loaded definitions until they
are explicitly booted out.

## macOS (M1)

dormant runs natively on macOS (arm64 and x86_64), no root required. This
milestone (M1) ships:

- DDC/CI display control (`dormantctl doctor ddcci`)
- The `macos-gamma-black` and `macos-display-sleep` blank controllers
- A CoreGraphics-based idle source
- Read-only diagnostics: `dormantctl doctor macos-idle`,
  `macos-display-sleep`, `macos-power`

`dormant-tray` runs as a native `NSStatusItem` menu-bar item on macOS. See
[Tray autostart: macOS (launchd)](#macos-launchd) to install and start its
LaunchAgent with the daemon.

### From release (macOS)

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/legion-works/dormant/releases/latest/download/dormantd-installer.sh | sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/legion-works/dormant/releases/latest/download/dormantctl-installer.sh | sh
```

Binaries land in `~/.local/bin/`, same as Linux. The installer also prints
the next step — it deliberately does not run `dormantctl launchd install`
or `launchctl bootstrap` for you (that would start a background daemon
before you have configured it).

### Local Network access (macOS)

If `dormantd` connects to devices on your network (an MQTT broker, Home Assistant, or a Samsung TV), give it access to the local network.
At the Local Network prompt, select **Allow**.
If you denied access, open **System Settings → Privacy & Security → Local Network**.
Enable access for `dormantd`.
After a rebuild or update, macOS can show the prompt again.

### LaunchAgent (macOS)

dormant ships per-user `LaunchAgents` — the macOS analog of the systemd user
units above — as checked-in daemon and tray plists:
`crates/dormantd/share/com.legionworks.dormant.plist` and
`crates/dormant-tray/share/com.legionworks.dormant-tray.plist`.
`dormantctl launchd install` embeds byte-identical copies at build time.

Install it (idempotent, non-root — writes only under your home directory):

```bash
dormantctl launchd install
```

This atomically copies both plists to their canonical paths under
`~/Library/LaunchAgents/`, mode `0644`. It does **not** start either agent —
bootstrap them explicitly:

```bash
launchctl bootstrap gui/$UID "$HOME/Library/LaunchAgents/com.legionworks.dormant.plist"
launchctl bootstrap gui/$UID "$HOME/Library/LaunchAgents/com.legionworks.dormant-tray.plist"
```

Check status and force an immediate (re)start:

```bash
launchctl print gui/$UID/com.legionworks.dormant
launchctl kickstart -k gui/$UID/com.legionworks.dormant
```

Reload config the same way as Linux — signal, not restart:

```bash
launchctl kill HUP gui/$UID/com.legionworks.dormant
```

Daemon logs land at `~/Library/Logs/dormant/dormantd.log` (stdout) and
`dormantd.err.log` (stderr). Tray logs are
`~/Library/Logs/dormant/dormant-tray.log` (stdout) and
`dormant-tray.err.log` (stderr). Each LaunchAgent's `ProgramArguments`
creates that directory and redirects into it before `exec`-ing the binary,
so the shell never lingers as a supervisor.

To stop and remove:

```bash
launchctl bootout gui/$(id -u)/com.legionworks.dormant
launchctl bootout gui/$(id -u)/com.legionworks.dormant-tray
dormantctl launchd uninstall
```

`launchd uninstall` only removes the two canonical files. It does not boot
out a still-loaded label, so run `bootout` first or launchd will keep the
last-loaded definition in memory after the on-disk files are gone.

**Lifecycle semantics** (see the plist's own comments for the full
rationale):

- `RunAtLoad=true` + `KeepAlive.SuccessfulExit=false`: dormantd starts
  immediately on bootstrap/login and is relaunched whenever it exits,
  except a clean `exit 0`.
- `ThrottleInterval=10`: launchd will not restart dormantd more than once
  every 10 seconds — the only restart-rate control here, this is a
  crash-loop *rate* limiter, not a liveness check.
- **No watchdog parity.** Unlike the systemd unit's `WatchdogSec=150`
  engine-liveness ping, launchd has no built-in mechanism to detect a
  dormantd that is *running but wedged* (hung without exiting). A wedged
  daemon on macOS is invisible to launchd and will not be restarted;
  `dormantctl doctor exercise <display>` and the emergency-wake path (see
  [Troubleshooting](./troubleshooting.md#emergency-wake)) are the operator
  recourse there, independent of the supervisor.
- **Composition with boot-rollback.** The [crash-loop / last-known-good
  rollback logic](./watchdog-rollback.md) is entirely supervisor-agnostic —
  it counts dormantd process starts sharing a config fingerprint within a
  sliding window from its own state files, not from systemd or launchd.
  So on macOS, launchd's 10-second `ThrottleInterval` paces the restarts
  the same way systemd's `RestartSec=2` does on Linux, and the crash-loop
  counter behind it still trips and rolls back to the last-known-good
  config after repeated failed starts — the supervisor differs, the
  rollback guarantee does not.
