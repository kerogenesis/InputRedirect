# Contributing to InputRedirect

InputRedirect is a Windows-only, user-mode program that redirects keyboard and
mouse input through a real, signed HID driver. It installs the driver, plugs in
virtual devices, intercepts input with low-level hooks, and re-sends it through
the driver.

Most changes touch one of three things: the Win32/NT boundary, the hooks, or
the per-event hot path. Read this file before opening a pull request.

## Reporting an issue

A report is only useful if it can be told apart from a machine-specific
problem, so include the Windows build and whether Memory integrity (HVCI) is
on, the sentence the program printed, whether Logitech G HUB, the LampArray
service or another Logitech driver was installed, and what you did, expected,
and saw instead. Anti-cheat software blocking the driver is expected rather
than a bug; see the Compatibility section of the README.

## Where things live

| Path             | What is in it                                                     |
| ---------------- | ----------------------------------------------------------------- |
| `src/main.rs`    | Entry point and exit codes                                        |
| `src/error.rs`   | The crate's error type; every failure path goes through it        |
| `src/app/`       | Startup, shutdown, single-instance guard, and the menu actions     |
| `src/driver/`    | Driver install and removal, virtual devices, IOCTLs, the watchdog  |
| `src/redirect/`  | The hooks, the decision made per event, echo suppression, combos   |
| `src/hid/`       | HID report formats, modifier flags, scan code tables               |
| `src/ui/`        | Console output: layout, colours, the menu, keypress reading        |
| `drivers/`       | The bundled signed driver package                                  |
| `res/`           | Application manifest and icon resources                            |
| `build.rs`       | Embeds the manifest and resources                                  |

## How one keystroke travels

1. **The hook receives it.** `src/redirect/hook.rs` installs a low-level
   keyboard and mouse hook on a thread of its own and runs a message loop there,
   because that is how Windows delivers hook callbacks. The hooks are replaced
   every 30 seconds: Windows drops one whose callback overran
   `LowLevelHooksTimeout`, and no call reports that a handle has left the chain.
2. **The engine decides.** `src/redirect/mod.rs` turns the event into one of a
   few outcomes: pass it through, swallow it, or send it through the driver. The
   decision is a plain function over the event, which is why it is the part with
   the most tests.
3. **Our own echo is let through.** The virtual keyboard is a real HID device,
   so a report we send arrives back at our own hook a moment later.
   `src/redirect/echo.rs` recognises it and passes it on untouched - without
   that, the first keystroke would go round for ever.
4. **Only `Ctrl` is redirected among modifiers.** `src/redirect/combo.rs` tracks
   `Shift`, `Alt`, and `Win` so shortcuts using them pass through to Windows on
   the physical keyboard instead of splitting across devices. `Ctrl` is written
   into the report's modifier byte so `Ctrl+<key>` hotkeys reach games and
   remote apps via the virtual device.
5. **The report is built.** `src/hid/` turns the event into the bytes a device
   sends: `scancode.rs` maps the key to its HID usage, `keyboard.rs` fills the
   modifier byte and six key slots, `mouse.rs` the buttons and three signed
   deltas. Nothing here knows about Windows, which makes it the easiest place to
   start reading.
6. **The driver sends it.** `src/driver/ioctl.rs` holds the request layout,
   `src/driver/device.rs` the open handle. The original event is swallowed, so
   the application only ever sees the one that came from the virtual device.

Pointer movement and the wheel are deliberately not redirected: they carry no
information an application checks the device for, and passing them through the
driver only adds latency and jitter to the pointer.

## Running and checking

It is Windows on `x86_64` only, with no cross-platform path and no stub. The
manifest requires administrator rights, so it either runs elevated or exits. And
it installs a driver package into the system driver store, creates a root
device, and can ask for a reboot to finish; removing the driver is a separate
action in the menu, not something that happens on exit.

Run these locally on Windows first; CI runs them in the same order and stops at
the first complaint:

```
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

Treat an actual run as a deliberate act on a machine you are willing to have a
driver installed on.

Notes that catch people out:

- **A new Win32 call needs its feature.** The `windows` crate is compiled with
  an explicit feature list in `Cargo.toml`, and an API from an unlisted module
  fails to compile as an item that does not exist. The crate also moves between
  versions: check what the pinned one provides, not the name a tutorial uses.
- `--locked` means `Cargo.lock` must already match `Cargo.toml`, so a dependency
  change carries its lock file in the same commit. A separate job audits that
  lock file, so a new dependency with a known advisory fails the build too.
- Clippy runs with `pedantic` and `-D warnings`: an item named in a doc comment
  has to be in backticks, and every `unsafe` block needs a `SAFETY:` comment.
- `rustfmt` runs with default settings, so an argument list wider than 60
  characters is split even though the line would fit in 100.
- Every commit on the branch should build on its own. Do not split a signature
  change and its call sites into separate commits.

## Pinned on purpose

Each of these looks like an oversight or a simplification waiting to happen. A
change to one needs its own pull request and a stated reason.

- **The toolchain pin, `rust-version`, and `incompatible-rust-versions =
  "fallback"`.** A dependency published upstream must not raise the compiler
  this project builds with, which is how a new `indexmap` broke a commit that
  had not changed.
- **The target and `+crt-static` in `.cargo/config.toml`.** The binary has to
  run where nothing is installed, which is the situation this program exists
  for. CI scans it for dynamic CRT imports, and the workflows keep `RUSTFLAGS`
  unset because setting it drops the flag.
- **Fat LTO, one codegen unit, `strip`.** Smaller and faster, and nothing here
  needs symbols at run time.
- **`panic = "unwind"`.** The hook callback and the console handler both catch
  a panic to leave the keyboard and mouse usable. `abort` would skip that and
  every destructor, and a stuck modifier key outlives the process.
- **The offsets, sizes and IOCTL codes in `src/driver/ioctl.rs`.** They were
  read out of one build of the driver, which reads those bytes at fixed
  positions. The assertions are the specification: update one deliberately,
  never relax it to make a build pass.
- **The hook architecture, and redirecting neither pointer movement nor the
  wheel.** The callback sits on the system input path, where extra work is
  latency for every keystroke, and a pointer that goes through the driver only
  gains jitter.
- **Installing the driver, and stopping the Logitech software that blocks the
  virtual devices.** G HUB plugs its own keyboard and mouse under the product
  ids this program needs, and a product id can only be taken once. The
  LampArray service blocks differently: it holds the virtual bus open, so
  Windows vetoes the re-bind and reports success anyway. Both are kept down for
  the whole session and only LampArray is started again on exit, because
  stopping G HUB loses nothing - profiles and macros live in its own files.
  Neither action touches other Logitech devices.
- **The driver checks in CI.** `drivers/` must be the expected package, each
  catalogue must be validly signed by the Windows Hardware Compatibility
  Publisher - the only signature an x64 kernel driver can carry, since the
  vendor submits the package and Microsoft signs it - and every INF must name
  Logitech as the vendor.

## Pull requests

- Keep pull requests small and focused. One concern per pull request; if a
  change needs a rename or a refactor to make sense, that is its own commit.
- Explain the issue and why the change fixes it. A diff that only says what it
  does cannot be reviewed - the reasoning is the part that has to be checked.
- Before adding new functionality, check that it does not already exist. There
  are small, purpose-built helpers for path encoding, process lookup, device
  enumeration and handle ownership.
- English only, everywhere: commit messages, commit bodies, pull request titles
  and descriptions, code, comments and documentation.

Titles follow conventional commit standards:

| Prefix      | Use for                                              |
| ----------- | ---------------------------------------------------- |
| `feat:`     | new feature or functionality                         |
| `fix:`      | bug fix                                              |
| `docs:`     | documentation or README changes                      |
| `chore:`    | maintenance tasks, dependency updates, etc.          |
| `refactor:` | code refactoring without changing behaviour          |
| `test:`     | adding or updating tests                             |

When a pull request spans several kinds of change, use the prefix that
describes its purpose, not the largest part of the diff. Individual commits
within the branch use the same prefixes.

## Code conventions

- `unsafe_op_in_unsafe_fn` is denied, so an unsafe call inside an `unsafe fn`
  needs its own block and its own `SAFETY:` note, not the function's.
- Names are words, not letters, and tests are named as sentences describing the
  property being pinned down, for example
  `a_plug_refused_while_the_bus_catches_up_is_asked_again`.
- Prefer RAII wrappers over paired open/close calls, and absolute paths over
  anything Windows would resolve through `PATH`.
- The hooks run on the system's input path, so work inside a callback is latency
  for every keystroke on the machine. Nothing goes in there that can block,
  allocate without need, or call out to Windows unnecessarily.
- Never let a panic cross an `extern "system"` boundary: unwinding out of a
  callback aborts the process, and an abort skips the destructors that release
  the virtual devices.

## Releasing

`ci.yml` checks and builds every push and pull request and keeps the binary as a
run artifact; it publishes nothing. `release.yml` runs only on a tag and is the
only thing that creates a release.

To publish version `X.Y.Z`:

1. Bump `version` in `Cargo.toml` and the `input-redirect` entry in
   `Cargo.lock` in the same commit, since CI builds with `--locked`.
2. Merge that through a pull request like any other change.
3. Tag the merge commit and push the tag:

```
git tag vX.Y.Z
git push origin vX.Y.Z
```

The tag has to match `Cargo.toml`, or the workflow refuses: an archive whose
name and executable disagree about the version is worse than no release. It
then verifies the driver files, runs the tests, builds, checks that the binary
really is statically linked, and publishes
`InputRedirect-X.Y.Z-x86_64-windows.zip` with a `.sha256` beside it and notes
generated from the commits since the previous tag. A suffixed tag, `vX.Y.Z-rc1`,
is published as a prerelease.

Nothing here deletes or rewrites a published release. One that went out wrong is
superseded by the next tag, not edited in place.
