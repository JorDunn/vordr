# vordr

Idle, sleep and lock wiring for [Saola](https://github.com/MidgardDesktop/hlidskjalf),
a Linux desktop environment built in Rust and targeting the
[niri](https://github.com/YaLTeR/niri) compositor. One `systemd --user`
daemon, one binary, unifying three concerns that gate each other and share
one state machine. `vordr` is also installed under the alias
`midgard-session`, which says what it does.

1. **Idle policy** (`ext-idle-notify-v1`) — lock the session after N minutes
   idle, power off the outputs after M.
2. **Before-sleep locking** (logind) — hold a `sleep` delay inhibitor, catch
   `PrepareForSleep`, spawn the locker, confirm the lock actually took
   effect, release the inhibitor. Also honors logind's session `Lock` signal
   (`loginctl lock-session`), which niri does not consume on its own.
3. **An `org.freedesktop.ScreenSaver` D-Bus shim** — so apps that ask the
   desktop to suppress idle the freedesktop way (Firefox playing a video is
   the canonical case) actually work. On a stock niri session this module
   runs inert, because niri already implements this interface itself; the
   shim exists for any other compositor and as defense in depth.

Beside these, it tells apps of other toolkits the Midgard mode and accent
color, it can show the desktop wallpaper and copy it for the login screen, and it
writes the niri settings that you make in Midgard: see
[Light, dark and accent color](#light-dark-and-accent-color-in-other-apps),
[Wallpaper](#wallpaper),
[Wallpaper on the login screen](#wallpaper-on-the-login-screen) and
[niri settings](#niri-settings). Those parts run on
their own, and a problem in them never affects the three above.

This daemon has no UI and draws nothing — see
[`PLAN.md`](PLAN.md) for the full design rationale and
[`CLAUDE.md`](CLAUDE.md) for the binding engineering rules (no `panic!`/
`unwrap`/`expect` on any runtime path, the sudo rule, the severity order
below).

## Why one daemon and not three

The three concerns above gate each other: an idle-lock and a before-sleep
lock must never stack a second locker on top of a live one, and a
ScreenSaver inhibit must suppress idle actions but never the before-sleep
lock (a lid close mid-movie must still lock). Splitting them into separate
processes would need an IPC layer whose only job is reassembling state that
already lives naturally in one process.

## Failure severity order (binding — see `CLAUDE.md`)

Every design decision in this crate is ranked against this ordering, worst
first:

1. **The machine suspends or idles with the session unlocked/exposed.**
2. **Suspend is blocked or delayed indefinitely.**
3. Spurious lock.

When two behaviors conflict, the lower-numbered one always wins. logind
itself caps delay inhibitors (`InhibitDelayMaxUSec`, ~5s on a typical
machine), so "blocked forever" is systemically impossible regardless of what
this daemon does — the design works within that cap rather than fighting it.

## Build

```bash
cargo build --release
```

Standard `cargo build`/`cargo test`/`cargo clippy --all-targets -- -D
warnings`/`cargo fmt --check` — see `CLAUDE.md`'s Commands section. No
system libraries beyond what `zbus` and `wayland-client` already need
(pure-Rust D-Bus and Wayland backends — no `libdbus`, no direct
`libwayland-client.so` link requirement).

## Install

User-level throughout — nothing here ever needs `sudo`.

`polkit` must be installed. Without it, logind refuses the sleep inhibitor
and the machine can go to sleep before the screen locks. The package depends
on it, but a manual install does not check.

```bash
install -Dm755 target/release/vordr ~/.local/bin/vordr
ln -sf vordr ~/.local/bin/midgard-session
install -Dm644 contrib/systemd/midgard-session.service \
    ~/.config/systemd/user/midgard-session.service
```

To change the settings in the Midgard settings app, also install the page
file (see [In the settings app](#in-the-settings-app)):

```bash
install -Dm644 contrib/pages/session.toml \
    ~/.local/share/midgard/pages/session.toml
```

A manual install also needs the portal routing file: see
[Screen sharing and file dialogs](#screen-sharing-and-file-dialogs).

If you installed the binary somewhere other than `~/.local/bin` (which must
be on the `PATH` the user manager sees), edit `ExecStart=` in the copied
unit file to match — the unit as shipped in this repo points at
`/usr/bin/vordr`, the path a distro package would use.

Then either enable the systemd unit (recommended — it gets
`Restart=on-failure` and the other fixes described in
[`contrib/systemd/midgard-session.service`](contrib/systemd/midgard-session.service)'s
own comments):

```bash
systemctl --user daemon-reload
systemctl --user enable --now midgard-session.service
```

...or, for the simplest possible setup with no process-supervision benefits,
a `spawn-at-startup` line in `~/.config/niri/config.kdl` (the same mechanism
this machine already uses for `saola-panel`):

```kdl
spawn-at-startup "midgard-session"
```

Prefer the systemd unit if you can: `Restart=on-failure` is what makes this
daemon self-healing after a crash, and `saola-panel`'s own README makes the
same recommendation for the same reason.

### Zero-touch install (the packaged path)

Everything above is the *development* install, and every manual step in it —
copying the unit, editing `ExecStart=`, fixing the user manager's `PATH`
(see Known limitations) — is an artifact of running out of `~/.local/bin`.
The packaged install ([`contrib/aur/PKGBUILD`](contrib/aur/PKGBUILD)) has
none of it, by design: install the package, log in, `loginctl lock-session`
works. Three mechanisms make that true, each solving one of the manual
steps:

1. **Binaries land in `/usr/bin`** — on the user manager's default `PATH`,
   so the shipped unit's `ExecStart=/usr/bin/vordr` is already
   correct and the default `locker` (`midgard-lockscreen`) resolves with no
   environment surgery.
2. **The package ships a static enablement symlink**
   (`/usr/lib/systemd/user/graphical-session.target.wants/`) — the same
   mechanism the big DEs use. systemd treats it exactly like
   `systemctl --user enable`, for every user on the machine, with no
   post-install commands. The matching
   `ConditionEnvironment=XDG_CURRENT_DESKTOP=niri` gate in the unit keeps
   it from also firing under GNOME/KDE on a dual-desktop machine, where a
   second sleep inhibitor, ScreenSaver shim, and locker would fight the
   resident DE (a failed condition is "skipped", not "failed").
3. **`WAYLAND_DISPLAY` comes from niri itself** — niri run as a proper
   session imports it into the user manager. A niri started some way that
   *doesn't* do that also never reaches `graphical-session.target`, so the
   unit consistently stays off rather than starting half-broken.

The upshot: the manual sections above exist for hacking on this repo; end
users of the Saola DE should only ever meet the package.

## Screen sharing and file dialogs

**Screen sharing does not work until `xdg-desktop-portal-gnome` is
installed.** This covers video calls, OBS and remote support. The GTK backend,
which the package depends on, cannot share a screen. The GNOME backend is
optional because it is a lot of GNOME software, and it also installs Nautilus:

```bash
sudo pacman -S --asdeps xdg-desktop-portal-gnome
```

Log out and in again afterwards. With Nautilus installed, "show in folder"
opens Nautilus when no other file manager is running.

The package installs
[`/etc/xdg/xdg-desktop-portal/niri-portals.conf`](contrib/portal/niri-portals.conf),
which decides which portal backend answers each request:

| Request | Answered by |
|---|---|
| File dialog | GTK |
| Access, notification | GTK |
| Secret | `gnome-keyring`, when installed |
| Settings (light or dark, accent color) | this daemon first, then GNOME and GTK |
| Screen sharing and all others | GNOME when installed, otherwise GTK where it can |

The file takes precedence over niri's own file in
`/usr/share/xdg-desktop-portal/`, and it keeps niri's entries. `/etc/xdg` also
comes before `/etc/xdg-desktop-portal/`, so its `default=` line wins over an
administrator's file there.

A `niri-portals.conf` also makes the portal ignore a `portals.conf` in the same
folder. So the portal does not read `/etc/xdg/xdg-desktop-portal/portals.conf`
while the package's file is there, and the same holds for a `portals.conf` of
your own in `~/.config/xdg-desktop-portal/` once you add a `niri-portals.conf`
beside it. Move the lines that you still want into `niri-portals.conf`.

`xdg-desktop-portal` reads one file from each configuration directory and goes
through them, highest first, for each request until one names a backend it can
use. To change the routing for one user, create or edit
`~/.config/xdg-desktop-portal/niri-portals.conf` with only the lines you
change, under a `[preferred]` header. For example, this gives you the GNOME
file dialog:

```ini
[preferred]
org.freedesktop.impl.portal.FileChooser=gnome;
```

Then restart the portal:

```bash
systemctl --user restart xdg-desktop-portal
```

Deleting a line does not remove that setting, because a lower file still
supplies it. A `default=` line in your file is tried before the lines for
single requests in the lower files.

A manual install does not add the routing file, and needs
`xdg-desktop-portal-gtk` installed. From the repository, copy the file to your
own configuration, tell the portal about this daemon, and restart the portal:

```bash
mkdir -p ~/.config/xdg-desktop-portal
cp --update=none contrib/portal/niri-portals.conf ~/.config/xdg-desktop-portal/
install -Dm644 contrib/portal/midgard-appearance.portal \
    ~/.local/share/xdg-desktop-portal/portals/midgard-appearance.portal
systemctl --user restart xdg-desktop-portal
```

The copy does not overwrite an existing file. If you already have one, add the
lines from `contrib/portal/niri-portals.conf` to it by hand. If you have a
`~/.config/xdg-desktop-portal/portals.conf`, the portal no longer reads it after
this copy.

## Light, dark and accent color in other apps

GTK, Qt and Electron apps ask the settings portal whether to be light or dark,
and for an accent color. This daemon answers with the mode and the theme from
`~/.config/midgard/theme.toml`. A change reaches running apps at once. An app
follows only as far as its toolkit does: many ignore the accent color.

The accent color is the theme's `interaction.active` color in windows. In the
Index theme that is black in light mode and off-white in dark mode.

**One place decides the color scheme, and the mode says which:**

| `mode` in `theme.toml` | What decides | Who answers the portal |
|---|---|---|
| `"light"` or `"dark"` | `theme.toml` | this daemon |
| `"auto"` | the GSettings key `org.gnome.desktop.interface color-scheme` | the GNOME or GTK backend |

With `"auto"`, Midgard follows the system, so this daemon gives no color scheme
of its own. Otherwise Midgard would follow its own answer. It still gives the
accent color, for the mode that the system asks for.

This daemon never writes the GSettings key. Midgard apps do, when you switch to
light or dark, and they write the same mode as in `theme.toml`. If another
program changes the key while the mode is `"light"` or `"dark"`, running apps
may switch for about a second, until this daemon repeats the Midgard mode.

If apps do not follow, check these:

- `xdg-desktop-portal` was started before the package was installed or upgraded.
  Log out and in, or run `systemctl --user restart xdg-desktop-portal`.
- A `default=` or `Settings=` line in your own
  `~/.config/xdg-desktop-portal/niri-portals.conf` is tried first. Add
  `org.freedesktop.impl.portal.Settings=midgard-appearance;gnome;gtk;` there.
- A theme that cannot be loaded, or a missing portal, gives a warning in
  `journalctl --user -u midgard-session -p warning`. Apps keep the colors of the
  last good theme, or get the default one. A new `mode` in a `theme.toml` that
  can be read still takes effect.
- A theme folder that cannot be watched gives a warning too. A change in it is
  not seen until something else in the theme files changes, or until the next
  login.

## Upgrading from saola-session

This daemon was called `saola-session`. It is now `vordr`, with the alias
`midgard-session`. The lock screen it starts is now the `gleipnir` package,
started as `midgard-lockscreen`.

- **Install `gleipnir` and `vordr` together, in one transaction.** With only
  one of the two renamed, the machine may not lock.
- The settings moved to the shared Midgard `config.toml`: see
  [Moving an old `session.toml`](#moving-an-old-sessiontoml). If your
  `locker` setting names `saola-lockscreen`, change it to
  `midgard-lockscreen`. The app does not read old names.
- The systemd user unit is now `midgard-session.service`.
  - A package install is started by the package's own symlink in
    `graphical-session.target.wants`. You do not need to enable it.
    If you ever enabled the old unit by hand, a dangling link stays in
    `~/.config/systemd/user/graphical-session.target.wants/`. It is harmless;
    delete `saola-session.service` there.
  - For a manual install, disable the old unit and enable the new one by
    hand. Run the first command before you delete the old unit file, then
    follow [Install](#install) to put the new files in place:

    ```bash
    systemctl --user disable saola-session.service
    # after installing the new files:
    systemctl --user daemon-reload
    systemctl --user enable midgard-session.service
    ```

  - Update your own drop-ins (`saola-session.service.d/`), niri
    `spawn-at-startup` lines and scripts that use the old names.
- **Log out and in again right after the upgrade.** The old daemon that is
  already running still calls `saola-lockscreen`, which the upgrade removes,
  so it cannot lock the machine until it is replaced. Do not suspend or leave
  the machine before you log out. After you log in, check the new daemon:

  ```bash
  systemctl --user status midgard-session
  systemd-inhibit --list   # expect a row with WHO=vordr
  ```

## Configuration — `[session]` in `~/.config/midgard/config.toml`

All Midgard apps share one settings file, and each app has its own table in
it. This daemon reads `[session]`, and the shared
[`[wallpaper]`](#wallpaper) and [niri](#niri-settings) tables. `[session]` is entirely optional; every knob
has a built-in default; it is read once at startup (no live reload — a
`systemctl --user restart` is cheap enough that live-reload isn't worth the
complexity).

The daemon reads the first of these files that exists. It does not merge them:

1. `config.toml` in the Midgard config folder: `$MIDGARD_CONFIG_DIR`, else
   `$XDG_CONFIG_HOME/midgard`, else `~/.config/midgard`. An empty environment
   variable is treated as unset.
2. `midgard/config.toml` in each folder of `$XDG_CONFIG_DIRS` (default
   `/etc/xdg`).

```toml
# ~/.config/midgard/config.toml — every key is optional.
[session]
locker = "midgard-lockscreen" # default; any command to spawn — no shell, plain argv
lock-before-sleep = true      # default

[session.idle]
lock-after-secs = 300         # whole seconds; omit to disable the idle lock
power-off-after-secs = 600    # whole seconds; omit to disable output power-off
```

In TOML, each key belongs to the table header above it. A `lock-before-sleep`
below `[session.idle]`, or above `[session]`, is a key the daemon ignores.

| Knob | Default | Notes |
|---|---|---|
| `session.idle.lock-after-secs` | disabled | Idle timeout before the daemon spawns the locker, in whole seconds. Absent means the idle lock is **disabled**, not "some fallback timeout" — the daemon does not even open a Wayland connection if both `[session.idle]` timeouts are absent. |
| `session.idle.power-off-after-secs` | disabled | Same value form as `lock-after-secs`, and an independent timeout: one does not imply or disable the other. Runs `niri msg action power-off-monitors` on expiry. |
| `session.locker` | `"midgard-lockscreen"` | The command spawned for every lock trigger (idle timeout, before-sleep, `loginctl lock-session`) — one spawn implementation, reused by all three. Resolved via `$PATH` at spawn time like any bare command. Split on whitespace only — no shell, no quoting, so a locker path that contains spaces is not expressible; this is deliberate (Architecture: a config file must not become a code-execution surface). |
| `session.lock-before-sleep` | `true` | Whether the before-sleep module spawns the locker on `PrepareForSleep`/`Lock` at all. |

**Resilience rule, stated once because it matters more than the schema
itself:** no malformed config can ever silence before-sleep locking. A
missing file, an unparseable document, or a single bad knob all fall back to
`lock-before-sleep = true` — never `false`. A bad config can silence
idle-lock (which is opt-in and defaults to disabled anyway) but never the
before-sleep concern, per the severity order above.

One bad value gets a warning that names the file and the setting, and only that
setting falls back to its default. A syntax error anywhere in `config.toml`, also in another
app's table, makes the whole file unreadable: the daemon then warns with the
file and the line, and uses the defaults for every setting.

### In the settings app

The Midgard settings app, [`ivaldi`](https://github.com/MidgardDesktop/ivaldi),
has a page for these settings, **Lock and idle**. It draws the page from
[`contrib/pages/session.toml`](contrib/pages/session.toml), which the package
installs in `/usr/share/midgard/pages`. The daemon does not need `ivaldi`.

The page saves a change to `config.toml` at once, and the daemon reads it at its
next start. To apply it, run
`systemctl --user restart midgard-session.service`, or log out and in.

A test checks the page file with `ivaldi check-page` when `ivaldi` is installed.
To use a build that is not, set `IVALDI` to its path before `cargo test`.

### Moving an old `session.toml`

Versions up to 0.3.1 read `~/.config/saola/session.toml` (or `session.toml` in
`$SAOLA_CONFIG_DIR` or `$XDG_CONFIG_HOME/saola`). That file is no longer read,
and the daemon does not move it for you. Until you do, the idle lock is off
and the screen locks before sleep. To move the settings by hand:

1. Open `~/.config/midgard/config.toml`, or make it if it does not exist.
2. Add a `[session]` header, and below it copy `locker` and
   `lock-before-sleep` from the old file.
3. Copy the old `[idle]` table below that, and change its header to
   `[session.idle]`. The keys and their values stay the same.
4. Run `vordr --check-config` and check that it prints your settings.
5. Delete the old file, then restart the daemon:
   `systemctl --user restart midgard-session.service`.

If the old file exists and `config.toml` has no `[session]` table, the daemon
writes one warning to the journal that names both files.

Version 0.1.0 and before used `session.kdl`, and the same warning appears for
that file. Its idle timeouts were in minutes and are now in **seconds**: KDL's
`lock-after 5` is `lock-after-secs = 300`. The `"30s"` and `"5m"` string forms
are gone, and a boolean is `true` or `false`, not `#true` or `#false`.

### Validating a config edit — `--check-config`

```bash
vordr --check-config
```

Loads the `[session]` table through the exact same loader the real daemon uses and
prints the resolved, effective config — including every per-knob fallback —
then exits. The settings go to standard output, and warnings and other log lines
to standard error. Any problem in the file (an unparseable document, a bad
`locker`, a `lock-after-secs` that isn't a positive whole number of seconds)
is printed as a warning that names the file, so a bad edit shows up as an
explicit complaint rather than a silently-defaulted value you have to infer.
To try a file without touching your own, set `MIDGARD_CONFIG_DIR` to a folder
that holds a `config.toml`. Set `RUST_LOG=debug` for more
detail; `RUST_LOG` unset defaults `--check-config` to `warn`-level output
(quieter than the real daemon's `info` default, since this is a
human-facing command meant to show only the config plus its complaints).

## Wallpaper

The daemon can show your desktop wallpaper. It starts `swaybg` with the image
from the `[wallpaper]` table, which all Midgard apps share:

```bash
sudo pacman -S --asdeps swaybg
```

```toml
# ~/.config/midgard/config.toml
[wallpaper]
path = "~/Pictures/beach.jpg" # absolute, or starting with ~/
```

**Remove your own `swaybg` line** when you set `path`, or two of them run. In
`~/.config/niri/config.kdl` it looks like this:

```kdl
spawn-at-startup "swaybg" "-i" "/home/ada/Pictures/beach.jpg" "-m" "fill"
```

Without a `path` the daemon starts no `swaybg`, and your own line works as
before. The daemon never stops a `swaybg` that it did not start.

- The image is scaled to fill every screen, and cut off where the shape
  differs. Screens that you plug in later get it too.
- A changed `path` shows within a few seconds, without a new login or a
  restart. The old image stays under the new one for 10 seconds, so for that
  time two `swaybg` processes run.
- New content in the same file does not show until the `path` changes or the
  daemon restarts.
- If `swaybg` is not installed, the image is missing or `config.toml` has a
  mistake, the journal gets one warning and the wallpaper stays as it is. After
  you put a missing image in place or install `swaybg`, change `path` or run
  `systemctl --user restart midgard-session`.
- A file that is not an image gives a black screen, because `swaybg` does not
  report it. Its message is in the journal.
- If `swaybg` ends by itself, it is started again up to 5 times, with longer
  waits in between.
- A problem with the wallpaper never affects idle, sleep or locking.

## Wallpaper on the login screen

The login screen cannot read your home folder. If you ask for it, the daemon puts
a copy of an image where the login screen can read it. This is off by default.

> **The copy leaves your home folder.** Anyone who can see the login screen can
> see the image, without a password. On the disk, only you, the login screen
> (the group `greeter`) and root can read the copy.

```toml
# ~/.config/midgard/config.toml
[wallpaper]
path = "~/Pictures/beach.jpg"
use_on_login_screen = true # share the desktop image, or:
# login_screen_path = "~/Pictures/forest.jpg" # share this one instead
```

`login_screen_path` needs no switch: naming an image there is enough to share it.

**To stop sharing**, remove `login_screen_path` and set `use_on_login_screen` to
`false` or remove it. The daemon then deletes the copy at once. If it cannot, the
journal gets a warning, and it tries again at the next change of the table and at
the next start. The daemon must run for this. Without it, delete the file
yourself: `rm /var/lib/midgard-wallpapers/$(id -u)/wallpaper`.

- It needs a [Modgud](https://github.com/MidgardDesktop/modgud) version with login
  wallpapers. That creates your folder in `/var/lib/midgard-wallpapers` when you
  log in. Without the folder the journal gets one warning. After you install
  Modgud, log out and in again.
- The image can be a JPEG, PNG or WebP. The copy is a new JPEG with at most 3840
  pixels on each side, already turned the right way up. Location, camera data and
  everything else beside the picture stay behind.
- A new image, or new content in the same file, updates the copy within a few
  seconds. The login screen shows it the next time it starts or you select your
  name.
- If the image is missing or cannot be read, the journal gets one warning. An
  older copy of the same file stays. A copy of any other image is deleted.
- After you choose another image, the copy of the old one stays for at most 10
  seconds. If the new image takes longer, for example because it keeps changing,
  the journal gets one warning and the login screen shows no image of yours until
  the new copy is ready. A restart of the daemon starts the 10 seconds again, and
  while `config.toml` has a mistake, the old copy stays until you correct it.
- The setting must not name the copy itself, or another file in your folder in
  `/var/lib/midgard-wallpapers`. That gives one warning and no copy.
- While `config.toml` has a mistake, the copy stays as it is.
- The image is read in a separate process with at most 768 MiB of memory and 60
  seconds of processor time. That is enough for a photo of 48 megapixels. An image that needs more
  gives one warning.
- The daemon notes which image it copied in
  `~/.local/state/midgard/vordr/login-wallpaper`, so that it does not copy the
  same image at each start.
- A problem with the copy never affects idle, sleep or locking.

## niri settings

The settings app saves your keyboard, touchpad, mouse, monitor, layout and key
binding settings in the shared `config.toml`. This daemon writes them, with the
look of your Midgard theme, to two files beside your niri config. niri uses them
only when your `~/.config/niri/config.kdl` includes them. You need niri 26.04 or
later. Add these two lines yourself; the daemon never changes `config.kdl`:

```kdl
// The first line of config.kdl:
include optional=true "midgard-outputs.kdl"

// ... all your own settings ...

// The last line of config.kdl:
include optional=true "midgard.kdl"
```

The place matters. For a monitor, niri uses the first `output` block. For all
other settings, the later one wins.

| File | What is in it |
|---|---|
| `midgard-outputs.kdl` | The monitors, from `[displays]` |
| `midgard.kdl` | `[input]`, `[layout]` and `[key-bindings]`, and the theme's borders, shadows, corners and colors |

The [libmidgard README](https://github.com/MidgardDesktop/libmidgard#niri-settings)
lists every key in these tables.

- **Do not edit the two files.** The daemon replaces them, and your changes are
  lost. Put your own settings in `config.kdl`.
- **If you already have a `midgard.kdl`**, for example from
  `midgard-theme export niri`, the daemon renames it to `midgard.kdl.bak` once and
  writes its own file. The same holds for `midgard-outputs.kdl`. One warning in the
  journal names both files. An older backup is never overwritten: the next one is
  `midgard.kdl.bak.1`. You no longer need to run the export command. A symbolic
  link with one of these names is renamed in the same way, and the file it leads to
  is not changed.
- **Changes apply at once.** A new setting, theme or mode rewrites the file, and
  niri loads it. With `mode = "auto"` the system's color scheme decides, as for
  [other apps](#light-dark-and-accent-color-in-other-apps).
- **What you do not set in Midgard is not written**, so your own `config.kdl`
  applies. niri takes some blocks whole, though. Once you set one key in Midgard for
  a monitor, the touchpad, the mouse or the keyboard layout (`xkb`), your own block
  for it no longer counts.
- **Some of your own settings still win** over `midgard.kdl`: a `Super+Q` binding
  over `Mod+Q`, and a window rule or a `layout` block inside an `output` or
  `workspace` over the global layout.
- **A wrong value is left out**, with one warning that names its key, such as
  `key-bindings."Mod+Foo"`. The daemon asks `niri validate` before it puts a file
  in place.
- **The last good files stay** when `config.toml` or the theme has a mistake, or
  when `niri validate` cannot run. The journal then has a warning, and the next
  change is tried again.
- The files go into the folder of `$NIRI_CONFIG` if that is set for the user
  manager, else into `$XDG_CONFIG_HOME/niri` or `~/.config/niri`. The daemon does not
  know about a config that you give to niri with `-c`.
- A problem with these files never affects idle, sleep or locking.

## Retiring the lock screen's interim session wiring

Before this daemon existed, `saola-lockscreen`'s `contrib/session/` directory
scaffolded the same three concerns with a shell script + `systemd --user`
unit for before-sleep locking, and a documented (but on this machine,
never-installed) recommendation to add `swayidle` for idle-lock. Its own
README says explicitly that this scaffolding exists only until a real
`saola-session` package does — that package is this one, now named `vordr`.
If you followed that README, retire its wiring now that this daemon covers the
same ground
with the actual state machine Architecture specifies (shared already-locked
checks across idle/sleep, a real confirmation deadline, `KillMode=process`
so a daemon restart can't kill a lock screen it just spawned, and the rest
of `docs/REVIEW-v0.1.md`'s fixes) rather than a best-effort shell script.

```bash
# 1. Stop and disable the interim before-sleep unit.
systemctl --user disable --now saola-lock-before-sleep.service

# 2. Remove the interim script and unit file (installed by that repo's own
#    contrib/session/README.md instructions).
rm -f ~/.local/bin/saola-lock-before-sleep
rm -f ~/.config/systemd/user/saola-lock-before-sleep.service
systemctl --user daemon-reload
```

```bash
# 3. If you ever added the recommended swayidle spawn-at-startup line,
#    remove it from ~/.config/niri/config.kdl:
#      spawn-at-startup "swayidle" "-w" "timeout" "300" "saola-lockscreen"
# vordr's own session.idle.lock-after-secs (config.toml, above) replaces it —
# swayidle itself can stay installed or be removed, your call; this daemon
# doesn't care either way, it just stops needing swayidle for locking.
```

```bash
# 4. Verify nothing from the old wiring is left running.
systemctl --user list-units 'saola-lock-before-sleep*'   # should be empty
pgrep -fa swayidle                                        # only relevant if you'd installed it
```

The manual lock keybind (`Mod+Escape` spawning the lock screen directly, now
as `midgard-lockscreen`) and the lock screen's PAM policy are **not** part of
this retirement — this daemon does not touch either. Set them up as the lock
screen's own README describes.

### PR-ready note for `saola-lockscreen/contrib/session/README.md`

The text below is meant to be pasted into a PR against the sibling repo,
pointing its interim wiring at this package. **Not applied here** — this
repo never edits another repo's files; Jordan (or a future stage in that
repo) applies it there.

> **This directory is retired.** `vordr`
> (https://github.com/MidgardDesktop/vordr) now owns idle policy,
> before-sleep locking and `loginctl lock-session` as a real daemon with a
> shared state machine across all three, replacing this directory's shell
> script + `systemd --user` unit + `swayidle` recommendation. See
> `vordr`'s README for install instructions and the exact commands
> to retire this directory's wiring. The PAM policy
> (`contrib/pam/saola-lockscreen`) and the manual lock keybind are unaffected
> and stay exactly as documented elsewhere in this file.

## Known limitations

- **Lock confirmation is `LockedHint` polling, not a hard guarantee.**
  `docs/SIGNALS.md`'s research (Stage 2) established that logind's
  per-session `LockedHint` property — set by niri itself once its lock
  state reaches `Locked(_)` — is the best available confirmation signal, and
  confirmed it empirically on a real session. But the before-sleep path
  still has a hard deadline (a few seconds, derived from logind's own
  `InhibitDelayMaxUSec`): if confirmation hasn't arrived by then, the
  inhibitor is released and the suspend proceeds anyway, on the reasoning
  that the locker was at least started and logind would force the issue
  within a few more seconds regardless. A pathologically slow locker start
  (cold page cache, a stalled PAM/vault check) can in principle still lose
  that race. The daemon logs loudly (`lock NOT confirmed within the
  deadline`) whenever this happens — `journalctl --user -u midgard-session -p
  warning` is where to look.
- **The logind side cannot be exercised in a nested niri.** A nested
  compositor is not a logind session — no `LockedHint`, no
  `PrepareForSleep`, nothing for `loginctl lock-session` to target. The
  before-sleep module (`sleep.rs`) is built to log-and-continue in that
  environment rather than crash (`CLAUDE.md`'s nested-niri testing rule),
  which is expected, not a bug, if you see it. One side effect: in a nested
  test, idle-lock spawns a fresh locker on every idle cycle rather than
  detecting an already-locked session (there is no `LockedHint` to read) —
  again expected in that environment only, never on a real session.
- **`active (running)` does not by itself prove the daemon is doing
  anything.** `systemd status` reports a process is alive, not that it
  holds a delay inhibitor or has a live logind connection. The unit
  self-heals from a startup-time logind outage (retried on a timer) and
  from a `systemd-logind` restart (detected via `NameOwnerChanged` and
  handled by dropping the stale inhibitor and re-acquiring), but the way to
  actually verify it is doing its job is:

  ```bash
  systemd-inhibit --list | grep vordr
  # Expect a `sleep`/`delay` row, WHO=vordr.
  ```

  An `active (running)` unit with nothing in that output means before-sleep
  locking is not currently protected — check
  `journalctl --user -u midgard-session -p warning` for why.
- **The locker's environment matters.** The locker inherits this daemon's
  environment, unmodified. Under `systemd --user` that is the user
  manager's environment, which contains `WAYLAND_DISPLAY` only if the
  compositor imported it there. If it's absent, the locker fails to connect
  to a compositor and dies — the only visible symptom is the
  `lock NOT confirmed within the deadline` warning, since this daemon never
  reads the locker's own output (Architecture's spawn-hygiene rule). Verify
  `loginctl lock-session` actually locks the screen **under systemd**
  (`systemctl --user status`), not only under an interactive `cargo run`
  from a terminal, which inherits a complete environment and cannot
  reproduce this gap.

  The same applies to `PATH`, with a different (and louder) symptom: the
  user manager's default `PATH` is the system directories only — no
  `~/.local/bin` — so the default `locker` (`midgard-lockscreen`) fails to
  spawn at all (`FAILED to spawn the locker … No such file or directory` in
  the journal; observed on this machine under the old names,
  2026-08-03). The general fix is to
  put `~/.local/bin` on the user manager's `PATH`:

  ```bash
  systemctl --user import-environment PATH   # immediate, this login only
  mkdir -p ~/.config/environment.d           # persistent, from next login
  echo 'PATH=/home/jordan/.local/bin:$PATH' \
      > ~/.config/environment.d/50-local-bin.conf
  ```

  The narrow alternative is an absolute path in `[session]`
  (`locker = "/home/jordan/.local/bin/midgard-lockscreen"`), but fixing the
  user manager's `PATH` also covers every other user unit that shells out
  to something in `~/.local/bin`.
- **A killed/crashed locker is not automatically re-spawned mid-session.**
  If the locker process dies while the compositor still considers the
  session locked (niri's own fallback per the lock screen's `CLAUDE.md`:
  a dead lock client leaves niri's own lock surface up, accepting no
  password), this daemon does not currently notice and re-spawn a
  replacement — only a fresh idle timeout, `Lock` signal, or
  `PrepareForSleep` triggers a new spawn attempt. `KillMode=process` in the
  shipped unit (see below) is what stops the *common* trigger for this
  (a daemon restart) from ever killing the locker in the first place; this
  limitation is about a locker that dies for some *other* reason.

## The systemd unit, and why it looks the way it does

[`contrib/systemd/midgard-session.service`](contrib/systemd/midgard-session.service)
is not systemd's defaults with a description slapped on — every non-default
line traces back to a specific finding in
[`docs/REVIEW-v0.1.md`](docs/REVIEW-v0.1.md) (Stage 7's exposure/silent-
failure audit), and the unit file's own comments name which one. In brief:

- `Restart=on-failure` with `RestartSec=2s` and `StartLimitIntervalSec=0` —
  this daemon's absence is a severity-1 condition, so it should retry
  forever rather than give up after systemd's default handful of fast
  restarts (which a lost boot-order race against the compositor could
  otherwise exhaust in under a second).
- `KillMode=process` — the single most important line in the file. systemd's
  default (`control-group`) kills every process in this unit's cgroup on
  every stop, including the stop half of a restart. This daemon spawns the
  locker as an ordinary child; without `KillMode=process`, restarting the
  daemon (for any of the reasons above) would also kill a lock screen it had
  just spawned, leaving niri's own no-password fallback surface up with no
  way in short of a VT switch.
- `OOMPolicy=continue` — by default systemd stops the whole unit when the
  kernel kills any process in it for lack of memory. A program that decodes a
  wallpaper must not take the sleep inhibitor with it.
- `After=graphical-session.target niri.service` / `PartOf=graphical-session.target`
  — ordered against what actually provides the Wayland socket, and torn
  down along with the graphical session rather than outliving it.

## Jordan-run end-to-end test sequence

**Nothing in this repo's stages, and nothing an agent working in this repo
does, ever runs `systemctl suspend` or suspends/locks a real session** — see
`CLAUDE.md`'s sudo rule and nested-niri testing rule. The sequence below is
for Jordan to run himself, in order, against the **fixed** code (this
stage's changes) — not the pre-review build. Two of `docs/REVIEW-v0.1.md`'s
findings (E-2's stale-inhibitor-after-a-logind-restart behavior, and I-6's
`WAYLAND_DISPLAY` environment requirement) can only be falsified by actually
running this sequence; everything upstream of it is read-only or unit-tested.

1. **Enable the unit** (after `cargo build --release` and the Install steps
   above):

   ```bash
   systemctl --user enable --now midgard-session.service
   systemctl --user status midgard-session.service
   ```

   Expect `active (running)` — but remember the known-limitations note
   above: this alone proves the process started, not that it's doing
   anything. Continue to step 2 before trusting it.

2. **Verify the delay inhibitor is actually held:**

   ```bash
   systemd-inhibit --list | grep vordr
   ```

   Expect one row, `WHAT=sleep`, `MODE=delay`, `WHO=vordr`,
   `WHY=Lock the session before sleep`. If this is empty, check
   `journalctl --user -u midgard-session -p warning` — either logind was
   unreachable at startup (should self-heal within `RECONNECT_INTERVAL`,
   30s) or `lock-before-sleep = false` is set in `[session]`.

3. **`loginctl lock-session`** — proves the `Lock` signal path and, per the
   known-limitations note above, must be checked with the daemon running
   under systemd (not `cargo run`) to actually exercise the environment gap
   I-6 describes:

   ```bash
   loginctl lock-session
   ```

   Expect the screen to lock within roughly the ~360ms `docs/SIGNALS.md`
   measured (warm). If nothing happens, check
   `journalctl --user -u midgard-session` for a `FAILED to spawn the locker`
   (most likely `~/.local/bin` missing from the user manager's `PATH` —
   see the locker-environment bullet under Known limitations for the fix)
   or a Wayland-connect error (`WAYLAND_DISPLAY` missing from the user
   manager's environment, I-6).

4. **A short idle-lock timeout**, to prove the idle path independent of the
   sleep path:

   ```bash
   # Temporarily, in ~/.config/midgard/config.toml:
   #   [session.idle]
   #   lock-after-secs = 20
   systemctl --user restart midgard-session.service
   ```

   Stop touching the keyboard/mouse for 20 seconds. Expect the locker to
   spawn and lock the screen; unlock, wait past the timeout again with no
   activity, and confirm it fires again (the re-arm-on-`Resumed` behavior).
   Revert `config.toml` and restart the unit when done.

5. **Only after 1–4 all pass**, the real suspend/resume round trip — the one
   step this whole plan has deliberately never performed:

   ```bash
   systemctl suspend
   ```

   Close the lid or run the command above, then resume the machine. Expect
   the locker to be on screen **at the moment the display comes back** —
   not the desktop, even briefly. Check
   `journalctl --user -u midgard-session` for `lock confirmed` (the happy
   path) versus `lock NOT confirmed within the deadline` (still safe — the
   locker was started, per the design — but worth knowing which one
   actually happened). Repeat at least once more to build confidence the
   result wasn't a one-off.

**Only after step 5 succeeds — twice, per the note above — is tagging
`0.1.0` Jordan's call to make.** That gate passed on 2026-08-05 (three
clean suspend round trips, lock confirmed before sleep each time, locker
on screen at resume) and `0.1.0` was tagged — see `CHANGELOG.md` and
`release-plz.toml`. The sequence above remains the recipe for verifying
any future release on real hardware.

## Credits

- [gleipnir](https://github.com/MidgardDesktop/gleipnir) — the session
  locker this daemon spawns as `midgard-lockscreen`, and the closest sibling and
  convention source for this repo's own `CLAUDE.md` and testing rules. Its
  `contrib/session/` directory was the interim scaffolding this package
  replaces.
- [saola-panel](https://github.com/MidgardDesktop/hlidskjalf) — source of this
  repo's layout conventions (`rust-toolchain.toml`, `rustfmt.toml`, the dual
  MIT/Apache license, `release-plz.toml`/`CHANGELOG.md` setup) and its own
  `contrib/systemd/saola-panel.service` as this daemon's unit-file template.
- [libmidgard](https://github.com/MidgardDesktop/libmidgard) — the design system
  every other Saola component depends on. This daemon has no UI and uses only
  the crates there that find and read the shared `config.toml` and the themes.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), your
choice.
