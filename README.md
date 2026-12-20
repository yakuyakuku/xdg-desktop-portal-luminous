# xdg-desktop-portal-luminous (personal patched fork)

Standalone patched fork based on [waycrate/xdg-desktop-portal-luminous](https://github.com/waycrate/xdg-desktop-portal-luminous) for wlroots compositors (Sway, etc.) with working per-window screen sharing, dark Discord-style picker UI, and instant thumbnail loading. All credit for the original portal goes to the [waycrate/xdg-desktop-portal-luminous](https://github.com/waycrate/xdg-desktop-portal-luminous) authors and contributors (full git history and `GPL-3.0-or-later` license preserved).

## Why this exists

I run **Sway** (Wayland) on Arch/CachyOS and wanted proper per-window screen sharing with a real preview picker in Vesktop/Discord — not `xdg-desktop-portal-wlr`'s monitor-only / dmenu-style picker.

When I switched to upstream `xdg-desktop-portal-luminous` on Sway, I ran into a pile of issues right out of the box:
- Sharing a window gave black screens or swapped R/B colors on AMD (RX 6600 / RADV returning `DRM_FORMAT_MOD_INVALID`), or stalled at 0 FPS until you switched back to the window.
- Having a hidden/XWayland app like Steam open deadlocked the portal's shared Wayland socket so nothing would capture or share at all.
- Vesktop/Chromium prompted 2–3 times before starting a stream, broke when trying to re-share a window after stopping, and showed stale thumbnails.
- The picker was bright light mode, lagged while waiting on blocking window screenshots, and hung `ScreenCast.Start` if you dismissed it.

So I patched it to make everything work properly on my own Sway machines (AMD RX 6600 desktop + Intel i5-1135G7 laptop). Upstream does not accept AI-assisted PRs, so I'm keeping this as a standalone fork instead of submitting it upstream.

**Disclaimer:**
- This is AI-assisted code.
- I am not going to maintain this. It exists strictly to make Sway screen sharing work on my own machines.
- If you're on Sway / wlroots and run into the same issues, feel free to use it or fork it as you see fit (GPL-3.0-or-later, same as upstream).

## Quick Install

No meson or ninja needed. Just clone and run `./install.sh`:

```sh
git clone https://github.com/yakuyakuku/xdg-desktop-portal-luminous.git
cd xdg-desktop-portal-luminous
./install.sh
```

What `./install.sh` does for you:
- Checks build dependencies first (and prints the exact `pacman`/`dnf`/`apt` install command if anything is missing).
- Builds the release binary directly with `cargo`.
- Installs the binary, `.portal`, D-Bus service, and systemd user unit into the right system path (`/usr/lib` on Arch, `/usr/libexec` on Fedora/Debian).
- Sets up `~/.config/xdg-desktop-portal/<desktop>-portals.conf` so `ScreenCast` & `Screenshot` use `luminous` while keeping `default=gtk` (so file pickers keep working).
- Writes a default dark theme config at `~/.config/xdg-desktop-portal-luminous/config.toml` and restarts `xdg-desktop-portal`.

**Arch / CachyOS package install (optional):**
```sh
cd contrib/PKGBUILD && makepkg -si
```

**Uninstall:**
```sh
./uninstall.sh
```

## Troubleshooting

- **Still getting the old picker or black screen?** Restart your app (Vesktop/Discord/browser) and run:
  ```sh
  systemctl --user restart xdg-desktop-portal
  ```
- **Check if the portal is actually running:**
  ```sh
  systemctl --user status xdg-desktop-portal xdg-desktop-portal-luminous
  ```
- **Verify portal routing:** check `~/.config/xdg-desktop-portal/sway-portals.conf` (replace `sway` with your `$XDG_CURRENT_DESKTOP`). Make sure `org.freedesktop.impl.portal.ScreenCast=luminous` is under `[preferred]`.

## What was fixed / changed

- Replaced shared `WayshotConnection::try_clone()` sockets with dedicated `WayshotConnection::new()` connections per thumbnail thread and per cast stream, so a single hidden/XWayland window (like Steam) can't freeze the whole portal. Deduplicated in-flight thumbnail threads so hung captures don't pile up.
- Decoupled Wayland capture from PipeWire `process()` using `mmap`'d capture and PipeWire `MemFd` buffers with a 3-slot recycled `Arc<Vec<u8>>` ring (no per-frame heap allocations or `pread`/`pwrite` syscalls), `StreamFlags::DRIVER` + `node.driver = true` + `pw_stream_trigger_process()`, event-driven pushing up to 240 FPS / native refresh rate, and a 30 Hz zero-copy keepalive for static windows.
- Fixed `SPA_PARAM_BUFFERS_dataType` pod serialization (`Choice(Flags)` instead of `Int`), avoided broken `DRM_FORMAT_MOD_INVALID` / R-B color swap on AMD GPUs, fixed PipeWire teardown drop order, disconnected streams before quitting the loop, removed panics inside PipeWire C callbacks, and guarded `close(fd)` / null `user_data`.
- Implemented spec-compliant backend `restore_data` `(suv)` instead of `restore_token` `s`, fixed `Session.Closed` signal signature from `(s)` to `()`, stopped `PersistMode::Application` from leaking cast threads on `Session.Close`, and wired `Request.Close`, `Esc`, and window close events so dismissing the picker never hangs `ScreenCast.Start`.
- Picker opens right away (`<20ms`) pre-filled from an in-memory `LAST_FRAME_CACHE` (which also seeds immediate re-shares and unfocused windows) while fresh thumbnails load asynchronously, downscaled to max `480x270`. Enabled the "Include cursor" toggle for ScreenCast, fixed `CloseBackgroundPrompt`, and switched font weights from `Medium`/`Semibold` to `Normal`/`Bold`.
- Trimmed `Cargo.toml` dependencies/features (dropped X11, unused image codecs like `rav1e`, `debug`, `svg`, `markdown`, `iced_exwlshell` `linux-theme-detection` / duplicate `zbus`, `libwayshot` `egl`, and unused `tokio` features; enabled `lto = "thin"` + `strip = true`), styled the picker dark (`#2B2D31` / `#1E1F22` / `#5865F2` accent), and fixed `Settings.ReadAll()` namespace matching.

---

# The Luminous portal:

An alternative to xdg-desktop-portal-wlr for wlroots compositors. This project is a stand alone binary and does not depend on grim.
`libwayshot` is used as the screencopy backend to enable screenshots.

![https://github.com/waycrate/xdg-desktop-portal-luminous/actions](https://github.com/waycrate/xdg-desktop-portal-luminous/actions/workflows/ci.yaml/badge.svg)

## Exposed interfaces:

1. org.freedesktop.impl.portal.RemoteDesktop
1. org.freedesktop.impl.portal.ScreenCast
1. org.freedesktop.impl.portal.ScreenShot
1. org.freedesktop.impl.portal.Settings
1. org.freedesktop.impl.portal.Background
1. org.freedesktop.impl.portal.Clipboard
1. org.freedesktop.impl.portal.Usb

## TODO:
1. org.freedesktop.impl.portal.InputCapture

Now InputCapture is implemented in the wrong way. But we already know how to fix it. Now it is broken, won't work

## Settings:

Luminous is configured through the following auto hot-reloaded file: `$XDG_CONFIG_FILE/xdg-desktop-portal-luminous/config.toml`.

And under `/etc/xdg/xdg-desktop-portal-luminous/config.toml`

```toml
color_scheme = "dark" # can also be "light"
accent_color = "#880022"
contrast = "higher" # enable higher contrast
reduced_motion = "reduced" # enable reduced motion
screenshot_permission_check = false # disable the permission check dialog
remote_permission_check = true # if set as false, will always try to skip the dialog, if there is only one screen
usb_permission_check = true # if set as false, will always try to skip the dialog
```

## How to set priority of portal backend:

The following file needs to be created `~/.config/xdg-desktop-portal/CURRENT_DESKTOP_NAME-portals.conf`.
(eg: For the `sway` desktop, `sway-portals.conf` must exist.)

Eg:
```
[preferred]
default=luminous
org.freedesktop.impl.portal.Settings=luminous;gtk
```

## Background autostart:

Applications that use `org.freedesktop.portal.Background.RequestBackground` can be autostarted by `xdg-desktop-portal`: when the request is granted, the frontend writes an XDG autostart desktop entry, which `systemd-xdg-autostart-generator` turns into an `app-*@autostart.service` unit on the next login.

Native apps have a bootstrap requirement before that can happen: the first `RequestBackground` call must come from a process whose application ID the portal frontend can identify. Flatpak and snap apps provide this through sandbox metadata, but native apps normally need to be launched by a session or launcher that puts them in an `app-*` systemd scope or service. uwsm or a one-off `systemd-run --user --scope --unit=app-...scope ...` command can provide that scope. A bare native launch cannot be granted background autostart, so no portal-written autostart entry is created.

Generated autostart units only run if the session starts `xdg-desktop-autostart.target`, or a compositor-specific wrapper target that starts it. Some wlroots sessions do not do this by default. For example, a Sway session can start its wrapper target from the compositor config:

```conf
exec systemctl --user start sway-xdg-autostart.target
```

Non-Flatpak apps have one more requirement: their `Exec=` command must be resolvable by the systemd user manager. A bare command such as `Exec=MyApp` is silently skipped by `systemd-xdg-autostart-generator` when the binary lives outside the manager's `PATH` (for example in `~/.local/bin`, which the user manager does not include by default). The app itself can avoid this by passing an absolute command to `RequestBackground`; a user can instead add the directory to the user manager environment (hand-editing the generated entry does not stick, since the portal rewrites it on the app's next request):

```ini
# ~/.config/environment.d/10-local-bin.conf
PATH=${HOME}/.local/bin:${PATH}
```

After changing `environment.d`, log out and back in or reboot so the user manager re-runs its generators and the autostart target starts the generated unit. `systemctl --user daemon-reload` re-runs the generators too, but it does not start a newly generated autostart unit; start that unit or restart the autostart target if you want to test it in the current session.

## Building:

```sh
meson build
ninja -C build install
```

## Requirements:

Build time requirements are marked with `*`.

1. cargo *
1. libclang *
1. meson *
1. ninja *
1. pipewire *
1. pkg-config *
1. rustc *
1. xkbcommon *
1. wayland
1. wayland-protocols *
1. glib-2.0 *
