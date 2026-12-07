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
screencast_chooser_cmd = "my-picker" # pick ScreenCast sources with this command instead of the built-in picker
```

### External source chooser

When `screencast_chooser_cmd` is set, ScreenCast runs it with `/bin/sh -c`
instead of showing the built-in picker. It only affects ScreenCast source
selection; the RemoteDesktop monitor picker is unchanged. If the headless
selector socket (`$XDG_RUNTIME_DIR/luminus_selector.sock`) exists, that socket
is used instead and the command is not run.

The command reads one JSON object on stdin:

```json
{
  "app_id": "org.mozilla.firefox",
  "screens": [
    {"name": "DP-1", "description": "Dell Inc. U2720Q", "width": 1920, "height": 1080, "thumbnail": "/run/user/1000/luminous-chooser-abc123/screen-0.png"}
  ],
  "windows": [
    {"title": "Inbox", "app_id": "org.gnome.Evolution", "thumbnail": null}
  ]
}
```

`width` and `height` are the output's logical size. `thumbnail` is the path of
a PNG preview (at most 640 px on its longer side), or `null` if the capture
or the file failed. The previews show screen contents, so they are written to
a private (`0700`) directory under `$XDG_RUNTIME_DIR` and removed when the
request finishes. `windows` is empty when the compositor cannot capture windows.

The command prints its answer as one line on stdout:

- `screen <index>` or `window <index>`: share that entry (0-based);
- `default`: show the built-in picker instead;
- `cancel`, or anything else: cancel the request.

A non-zero exit status also cancels the request. That includes a mistyped
command: `/bin/sh` exits with 127, which Luminous logs as a warning. The
built-in picker is shown only when `/bin/sh` itself cannot be started or the
request cannot be encoded. The command runs in its own process group; if the
session is closed while it runs, the group receives `SIGTERM`, then `SIGKILL`
after two seconds, and the request is cancelled. Persistent sessions are not
removed on close, so closing one does not stop its chooser.

The request is JSON so that a chooser can show names, sizes and previews
together. A line-based menu needs a small adapter, for example:

```toml
screencast_chooser_cmd = """jq -r '.screens | to_entries[] | "screen \\(.key) \\(.value.name) \\(.value.description)"' | wofi --dmenu | cut -d' ' -f1-2"""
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
