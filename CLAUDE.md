# vordr — agent instructions

Idle, sleep and lock wiring for Saola, a Linux desktop environment built in Rust.
The repository, program and package are `vordr` (https://github.com/MidgardDesktop/vordr),
with the alias `midgard-session`; the app was called `saola-session` before. It
starts the lock screen by its alias, `midgard-lockscreen` (package `gleipnir`).
Closest sibling and convention source: [saola-lockscreen](https://github.com/MidgardDesktop/gleipnir)
(the session locker this daemon spawns, now package `gleipnir`) — this file is
derived from its `CLAUDE.md`.
Repo-layout conventions (`rust-toolchain.toml`, `rustfmt.toml`, dual MIT/Apache
license) come from [saola-panel](https://github.com/MidgardDesktop/hlidskjalf). Target
compositor: **niri** (`ext-idle-notify-v1` for idle, logind for sleep/lock).

**This daemon has no UI and, uniquely among Saola components, no `libmidgard`
(formerly `saola-theme`) dependency** — it never draws anything. From that
repository it uses only `midgard-config` and `midgard-theme`, which read the shared
settings and theme files and pull in no iced. Full context and the decisions behind this
crate live in this repo's `PLAN.md` — its **Architecture** section is binding and
every stage subagent must read it before making changes; this file is the second
required read.

## Commands

```bash
cargo build
cargo test
cargo clippy --all-targets -- -D warnings   # CI gate — keep it green
cargo fmt --check                            # CI gate
cargo run                                    # real session: takes a sleep
                                              # inhibitor, opens a real Wayland
                                              # connection — see the nested-niri
                                              # testing rule below before running
                                              # anything that touches the Wayland
                                              # side
cargo run -- --check-config                  # Stage 3: print effective config, exit
```

## Architecture

Single binary crate (an app, not a library — no workspace), mirroring the
lockscreen's layout:

```
src/
├── main.rs                 # tokio event loop: wires modules, owns shutdown
├── config.rs                # [session] in config.toml: timeouts, locker command, toggles
└── modules/
    ├── mod.rs
    ├── appearance.rs         # mode and accent color for other toolkits (settings portal)
    ├── sleep.rs              # Stage 4 — logind: inhibitor, PrepareForSleep, Lock signal
    ├── idle.rs               # Stage 5 — ext-idle-notify-v1 policy engine
    ├── inhibit.rs            # Stage 6 — org.freedesktop.ScreenSaver shim
    ├── login_wallpaper.rs    # copies an image for the login screen
    ├── niri_files.rs         # writes the two niri include files that Midgard owns
    ├── wallpaper.rs          # runs swaybg for the shared [wallpaper] table
    └── wallpaper_settings.rs # follows that table for the two wallpaper modules
```

One daemon, one binary, unifying three concerns that share one state machine — the
explicit decision, made with Jordan, over separate `saola-idle`/`saola-session`
projects (the concerns gate each other; splitting them would need an IPC layer whose
only job is reassembling the shared state):

1. **Idle policy** via `ext-idle-notify-v1` (niri implements it): lock after N
   minutes, power off outputs after M (`niri msg action power-off-monitors`).
2. **Before-sleep locking** via logind: hold a `sleep` delay inhibitor, catch
   `PrepareForSleep`, spawn the locker, confirm the lock took effect, release the
   inhibitor. Also honors logind's session `Lock` signal (`loginctl lock-session`).
3. **An `org.freedesktop.ScreenSaver` D-Bus shim** so apps that inhibit idle the
   freedesktop way (Firefox video is the canonical case) actually suppress idle
   actions. Inhibits gate **idle only, never the before-sleep lock** — a lid close
   mid-movie must still lock.

`appearance.rs`, `wallpaper.rs`, `login_wallpaper.rs` and `niri_files.rs` are not further
concerns. They are conveniences that must never stop, delay or crash the three above. Each
has a thread and runtime of its own, shares no state with the three or with the others, and
may end without ending the daemon. The one thing shared is the channel with the `[wallpaper]`
settings: `wallpaper_settings.rs` fills it on a thread of its own, so neither wallpaper module
needs the other.

- `appearance.rs` serves the Midgard mode and accent color to other toolkits. With
  `mode = "auto"` it must never serve a color scheme: Midgard reads that value from the
  same portal, so its own answer would come back as the system's.
- `wallpaper.rs` runs `swaybg`. The thread that starts a `swaybg` must live as long as
  the module, because the kernel stops the `swaybg` when that thread ends.
- `login_wallpaper.rs` copies the image that `Wallpaper::login_screen_image` names to
  `/var/lib/midgard-wallpapers/<uid>/wallpaper`, under the contract "Login wallpapers" in
  `docs/ARCHITECTURE.md` of MidgardDesktop/modgud. **An image is never decoded in the daemon's own
  process**: a failed allocation aborts, and `catch_unwind` does not help. The daemon starts
  itself with `--convert-login-wallpaper`, and that process sets hard limits on its memory,
  time and output before it reads a byte (`login_wallpaper/convert.rs`). After an update of
  `image` or a decoder, measure the memory again. **Every call that asks the disk about the
  image goes through `login_wallpaper/disk.rs`**: on a network mount that hangs it never
  returns, and the module must still notice that sharing was turned off. **Every run and
  test of the daemon needs a scratch folder in `VORDR_LOGIN_WALLPAPERS_DIR`**, or it writes
  to and deletes from the real one, and no inherited `MIDGARD_STATE_DIR` or `XDG_STATE_HOME`.
- `niri_files.rs` writes `midgard-outputs.kdl` and `midgard.kdl` into the user's niri
  folder, and no other file there except a backup of a file that Midgard did not write.
  Text from `config.toml` must go through `quote` in `niri_files/render.rs`: unescaped, it
  could add a key binding that runs a program. Nothing is put in place that
  `niri validate` has not accepted. **Every run and test of the daemon needs a scratch
  `HOME`, `XDG_CONFIG_HOME` and `MIDGARD_CONFIG_DIR`, and no inherited `NIRI_CONFIG`**, or it
  writes to the real niri config. It uses the theme follower and the mode rule in
  `appearance/`, with file watches and a bus connection of its own.

### Failure severity order (binding — the rule everything else in this file serves)

1. Machine suspends or idles with the session unlocked/exposed.
2. Suspend blocked or delayed indefinitely.
3. Spurious lock.

When two behaviors conflict, prefer the lower number's safety. logind itself caps
delay inhibitors (`InhibitDelayMaxUSec`, typically ~5 s), so "blocked forever" is
systemically impossible — design within that cap, don't fight it.

### The sleep state machine (the safety core — binding)

```
Awake(inhibitor held) ──PrepareForSleep(true)──▶ LockPending(spawn locker,
  ▲                                                await confirmation)
  │                                                   │
  └──PrepareForSleep(false): re-acquire inhibitor──┐  │ confirmed, or deadline
                                                   │  ▼ (whichever first)
                                          ReadyToSleep(inhibitor released)
```

- The inhibitor is a file descriptor from logind's `Inhibit()`; releasing = dropping
  the fd. Taken at startup and **re-acquired on every resume before anything else** —
  a daemon that sleeps without holding it has silently become decorative.
- `LockPending` must resolve by **deadline even if confirmation never arrives**
  (severity rule 2, and logind would force it anyway): if the locker was spawned
  successfully, release and let sleep proceed, log loudly. If the spawn itself
  failed, still release, log at error level.
- If the session is already locked when `PrepareForSleep(true)` arrives, skip the
  spawn — never stack lockers.
- The lock-confirmation signal itself is Stage 2's research question — see
  `docs/SIGNALS.md` once it exists; do not guess at it.

### Idle policy

Two independent `ext-idle-notify-v1` notifications from config: `lock`
(spawn-if-not-locked, reusing the sleep module's spawn path — one implementation,
not two) and `power-off` (`niri msg action power-off-monitors`); each re-arms on the
protocol's resume event. An active ScreenSaver inhibit suppresses **new** idle
actions but never cancels an in-flight lock and never touches the sleep path. All
policy is a pure state machine over injected events — the Wayland and D-Bus plumbing
feed it, tests drive it directly.

## The no-panic rule (binding, severity-critical)

**No `panic!`/`unwrap`/`expect` on any runtime path**, clippy-enforced (the `cargo
clippy --all-targets -- -D warnings` gate above). This is not the lockscreen's
"user gets locked out" framing — it's stricter in a different direction. This
daemon's failure mode is **silent absence**: a crashed lockscreen leaves niri's own
lock surface on screen (its safety net); a crashed `vordr` leaves the machine
about to suspend with no inhibitor held, or idling with a lock action that will never
fire again, and nothing on screen says so. Systemd's `Restart=on-failure` (Stage 8)
covers a clean process death, but only if the death is prompt and total — a task that
panics inside a `tokio::spawn` without taking the process down, or a Wayland
connection that goes quietly dead without the daemon noticing, is worse than a crash:
it *looks* running. The death of a task of any of the three concerns (`sleep`, `idle`,
`inhibit`) should kill the process, not strand a half-alive daemon limping along missing
one of them. `appearance`, `wallpaper`, `wallpaper_settings`, `login_wallpaper` and
`niri_files` are the opposite case: their threads may end, and the daemon goes on, because
colors, a wallpaper and niri settings are no reason to leave the session unguarded even for a
restart. The no-panic rule covers their code all the same. Keep
Cargo's default `panic = "unwind"`: with `"abort"`, a panic in one of them would end the daemon.

## The sudo rule (binding)

**No stage or agent working in this repo ever runs `sudo`, or any command that needs
root.** This daemon is user-level throughout (`systemd --user`, the session D-Bus,
`ext-idle-notify-v1` as the logged-in user) — root should never be needed anywhere in
it; if a stage thinks it needs `sudo`, that is a design smell to flag, not a command
to run. The package (`contrib/aur/PKGBUILD`) does install files for the whole system:
the unit and its enablement link under `/usr/lib/systemd/user/`, the portal routing file
in `/etc/xdg/xdg-desktop-portal/` and the `.portal` file under
`/usr/share/xdg-desktop-portal/`. Only the maintainer installs it. `contrib/systemd/
midgard-session.service` (Stage 8) is a *user* unit — a manual install puts it in the
user's own folders and uses `systemctl --user`, never anything under `/etc`.

## The nested-niri testing rule (binding, with this repo's logind caveat)

Live Wayland-side testing follows the lockscreen's nested-niri procedure — see its
`CLAUDE.md` for the full step-by-step (spawn `niri -c /tmp/nested-niri.kdl &` without
`--session`, override `NIRI_SOCKET` explicitly since the shell's own points at the
*real* outer niri, run the daemon against the nested `WAYLAND_DISPLAY` only, tear
down when done). That procedure exercises `idle.rs` (Stage 5): short idle timeouts
against the nested compositor, watching the locker spawn inside it.

**The logind side cannot be tested nested — this is this repo's caveat on top of the
lockscreen's rule.** A nested niri is not a logind session: it has no
`LockedHint`, receives no `PrepareForSleep`, and `loginctl lock-session` has nothing
nested to target. `sleep.rs` (Stage 4) must therefore **log-and-continue when its
logind side is degraded in a nested test, never crash** — a nested run exercising
`idle.rs` while `sleep.rs` sits inert for lack of a real session is expected and
correct, not a bug to chase. Real-session logind checks are **Jordan-driven,
read-only where possible** (`busctl get-property`, `systemd-inhibit --list`,
`journalctl --user -u midgard-session`), and **no stage or agent ever suspends the
host**. On the host, suspend/resume end-to-end is a Jordan-run test; the README
documents the sequence.

**Exception: agents may run `systemctl suspend` inside a disposable VM** (Jordan's
decision, 2026-12-25). Send the command to the guest explicitly, for example over SSH,
and in that same command check that `systemd-detect-virt --vm` succeeds, so that a
dropped connection or a wrong shell cannot suspend the host:
`ssh <vm> 'systemd-detect-virt --vm && systemctl suspend'`.

## Testing strategy (binding — see Architecture and PLAN.md's per-stage detail)

- **Traits + fakes over live buses**: `sleep.rs` and `inhibit.rs` abstract
  logind/D-Bus behind small traits (the lockscreen's `Authenticator` pattern); the
  state machines are unit-tested exhaustively with fakes (confirm, timeout,
  spawn-failure, already-locked, inhibit-during-idle variants) — no D-Bus in tests.
- **Nested niri** exercises the Wayland side live, per the rule above.
- Suspend/resume end-to-end is Jordan-run on the host. Agents may run it inside a
  disposable VM, per the rule above.

## Conventions

- Jordan is newer to Rust: comment the non-obvious (async task ownership, the
  synchronous-Wayland-to-async bridge, the state machines' trait/fake boundary) as
  teaching notes; prefer explicit code over clever abstraction.
- Copy the established module pattern for new modules (read an existing sibling's
  first): a small trait for the external dependency (D-Bus, Wayland), a pure state
  machine over injected events, unit tests driving the machine through a fake.
- **Dependency survey (2026-08-02, Stage 1) — see `Cargo.toml` for the full
  reasoning inline; summary here for quick reference:**
  - **`tokio`** — `rt-multi-thread`, `macros`, `signal`, `time`, `sync`, `process`.
    Unlike the siblings' minimal `rt` + `sync` (they get a runtime for free from
    iced's own `tokio` feature and only ever `spawn_blocking`), this daemon *is*
    the runtime owner — it needs to build one and run several independent
    long-lived tasks concurrently, hence `rt-multi-thread` over `current_thread`.
  - **D-Bus: `zbus`, not `dbus-rs`.** `dbus-rs` binds the system `libdbus` C
    library (needs its headers/pkg-config at build time, sync-first with async
    bolted on via a separate `futures` feature stack); `zbus` is pure Rust, native
    async, and already what `saola-panel` depends on
    (`default-features = false, features = ["tokio"]`) — matching it means every
    Saola component that talks to the session bus does so through the same wire
    implementation.
  - **`wayland-protocols` needs `features = ["staging", "client"]`** to expose
    `ext-idle-notify-v1` — it's a staging protocol, not in the stable set. Verified
    directly (not just read off docs): with those features, the types resolve at
    `wayland_protocols::ext::idle_notify::v1::client::{ext_idle_notifier_v1::
    ExtIdleNotifierV1, ext_idle_notification_v1::ExtIdleNotificationV1}`.
  - **Settings: `midgard-config` (2026-12-26 amendment — replaces the `toml = "0.9"`
    this crate used for its own `session.toml`).** Every Midgard app reads one table of
    the shared `config.toml`; ours is `[session]`. The crate owns the path rules and the
    TOML parsing, so this repo has neither. The parse style does not change: the table
    is hand-walked (a hand-written serde `Visitor`, no derive), so one bad knob warns by
    name and degrades alone — a derived deserializer would fail the whole table at
    once. `lock-before-sleep` is `true` on every path except a well-formed `false`,
    which the severity order demands. `midgard-theme` is a direct dependency for
    `paths::config_dir` and for the theme that `appearance.rs` reads; its tag moves
    together with `midgard-config`'s.
  - **Logging: `tracing` + `tracing-subscriber`, not the siblings' `eprintln!`.**
    Both siblings are interactive iced apps with someone watching the screen, where
    a bare `eprintln!` is one line among others a person just saw happen. This is a
    headless `systemd --user` daemon — the severity order above has to survive into
    `journalctl` as levels an operator can filter on after the fact, which
    `error!`/`warn!`/`info!`/`debug!` give and undifferentiated stderr lines don't.
    `tracing-subscriber`'s `fmt` layer writes to stderr (systemd already journals
    that for every unit — no `tracing-journald` direct-socket dependency needed);
    `env-filter` gives `RUST_LOG`-driven verbosity without a recompile.
  - **No `iced`, no `libmidgard`** — this crate has no UI (Architecture, above).
