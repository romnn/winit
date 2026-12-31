The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

The sections should follow the order `Added`, `Changed`, `Deprecated`,
`Removed`, and `Fixed`.

Platform specific changed should be added to the end of the section and grouped
by platform name. Common API additions should have `, implemented` at the end
for platforms where the API was initially implemented. See the following example
on how to add them:

```md
### Added

- Add `Window::turbo()`, implemented on X11, Wayland, and Web.
- On X11, add `Window::some_rare_api`.
- On X11, add `Window::even_more_rare_api`.
- On Wayland, add `Window::common_api`.
- On Windows, add `Window::some_rare_api`.
```

When the change requires non-trivial amount of work for users to comply
with it, the migration guide should be added below the entry, like:

```md
- Deprecate `Window` creation outside of `EventLoop::run`

  This was done to simply migration in the future. Consider the
  following code:

  // Code snippet.

  To migrate it we should do X, Y, and then Z, for example:

  // Code snippet.

```

The migration guide could reference other migration examples in the current
changelog entry.

## Unreleased

### Added

- On Wayland, add `WindowExtWayland::activate_for_click_in`.
- On Wayland, implement `FromStr` for `Theme`.
- On macOS, add `CustomCursorSourceExtMacOS::with_scale_factor`.
- Send `WindowEvent::Occluded` when the compositor suspends a window on Wayland or the window manager minimizes it on X11.

### Changed

- On Wayland, update `smithay-client-toolkit` to 0.20, `sctk-adwaita` to 0.11, and `calloop` to 0.14.
- On X11, `Window::fullscreen` follows the window manager, unless the window asked for a certain monitor or a video mode.
- On X11, leave the place of a window with `Fullscreen::Borderless(None)` to the window manager, also on the way back.

### Fixed

- On macOS, a drag of the window no longer drops an aspect ratio that the application has set.
- On Wayland, take the fine steps of a wheel, as parts of a `MouseScrollDelta::LineDelta`.
- On X11, report when files are dropped and deliver their list or a read failure with the same ID.
- On X11, wait for the file list before completing a drop and report success only if it contains a local file.
- On X11, a key that is pressed right after a window gets the focus is no longer reported as a synthetic press first.
- On X11, mouse scroll button events no longer cause duplicated `WindowEvent::MouseWheel` events.
- On Windows, report `TouchPhase::Cancelled` when the system takes a touch away, and end each touch once.
- On Windows, save the placement of a window before it gets fullscreen with the length that `GetWindowPlacement` asks for.
- On Windows, let the screen saver start in fullscreen mode.
- On Windows, resize a borderless fullscreen window to fit its new monitor when it moves between displays.
