//! Linux helpers for synthesising OS-level input events via a shared `uinput`
//! virtual device.
//!
//! The device is created lazily on first use. If `/dev/uinput` is inaccessible
//! (missing group membership or udev rule) every call logs a `warn` and returns
//! without panicking.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    LazyLock, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode};
use zbus::blocking::Connection as DbusConn;

use openlogi_core::binding::{
    Action, Effect, HeldKeys, KeyCombo, MediaKey, MouseButton, NativeAction, ScrollDirection,
    Shortcut,
};
use openlogi_core::scroll::ScrollDelta;

use super::{HeldChordKind, HeldKey, HeldOutput, KeyPhase, QuantizedScroll, ScrollQuantizer};

mod layout;
mod text;

pub(super) use text::type_text;

#[cfg(test)]
pub(super) use layout::LayoutKey;
use layout::{InjectorLayout, SessionLayout};
pub(super) use layout::{LayoutLookup, LayoutUnknown};

const HIGH_RES_UNITS_PER_TICK: f64 = 120.0;

#[derive(Default)]
struct ScrollOutput {
    high_resolution: ScrollQuantizer,
    legacy: ScrollQuantizer,
}

static SCROLL_OUTPUT: LazyLock<Mutex<ScrollOutput>> =
    LazyLock::new(|| Mutex::new(ScrollOutput::default()));

pub(super) fn execute(action: &Action) {
    match action.effect() {
        Effect::None => {}
        // BTN_SIDE/BTN_EXTRA are the evdev side buttons ("back"/"forward") browsers
        // handle natively.
        Effect::Click(button) => super::click_mouse(button),
        Effect::Shortcut(shortcut) => press_combo(&combo(shortcut)),
        Effect::Key(combo) | Effect::HeldKey(combo) => press_combo(combo),
        Effect::Scroll(direction) => dispatch_scroll(direction),
        Effect::Media(key) => dispatch_media(key),
        Effect::Native(native) => dispatch_native(action, native),
        Effect::Script(script) => super::dispatch_script(script),
        Effect::Text(text) => super::text::dispatch(text),
        Effect::AgentSide => {
            tracing::debug!(
                action = action.label(),
                "device action handled by hook/HID layer"
            );
        }
    }
}

/// The evdev code after `BTN_TASK`, emitted for extra mouse button 9.
const BTN_9: KeyCode = KeyCode::new(0x118);

fn mouse_button_code(button: MouseButton) -> KeyCode {
    match button {
        MouseButton::Left => KeyCode::BTN_LEFT,
        MouseButton::Right => KeyCode::BTN_RIGHT,
        MouseButton::Middle => KeyCode::BTN_MIDDLE,
        MouseButton::Back => KeyCode::BTN_SIDE,
        MouseButton::Forward => KeyCode::BTN_EXTRA,
        // The evdev mouse-button codes after BTN_EXTRA, in order, so X11
        // (libinput: BTN_SIDE + n -> button 8 + n) sees a contiguous run.
        // 0x118 has no named constant but is still in the BTN_MOUSE range.
        MouseButton::Button6 => KeyCode::BTN_FORWARD,
        MouseButton::Button7 => KeyCode::BTN_BACK,
        MouseButton::Button8 => KeyCode::BTN_TASK,
        MouseButton::Button9 => BTN_9,
    }
}

/// Parsed through [`KeyCombo`]'s existing, tested `FromStr` rather than
/// hand-built keycode lists — the table stays a flat, auditable list of
/// chord strings instead of a second modifier-encoding call site.
fn combo(shortcut: Shortcut) -> KeyCombo {
    let text = match shortcut {
        Shortcut::Copy => "Ctrl+C",
        Shortcut::Paste => "Ctrl+V",
        Shortcut::Cut => "Ctrl+X",
        Shortcut::Undo => "Ctrl+Z",
        // Ctrl+Shift+Z matches the macOS ⌘⇧Z convention (see `Shortcut::Redo`
        // doc on `Action`); Ctrl+Y is the GTK/LibreOffice convention and is
        // left to a `CustomShortcut` binding.
        Shortcut::Redo => "Ctrl+Shift+Z",
        Shortcut::SelectAll => "Ctrl+A",
        Shortcut::Find => "Ctrl+F",
        Shortcut::Save => "Ctrl+S",
        Shortcut::BrowserBack => "Alt+Left",
        Shortcut::BrowserForward => "Alt+Right",
        Shortcut::NewTab => "Ctrl+T",
        Shortcut::CloseTab => "Ctrl+W",
        Shortcut::ReopenTab => "Ctrl+Shift+T",
        Shortcut::NextTab => "Ctrl+Tab",
        Shortcut::PrevTab => "Ctrl+Shift+Tab",
        Shortcut::ReloadPage => "Ctrl+R",
    };
    super::parse_shortcut(text)
}

pub(super) fn press_combo(combo: &KeyCombo) {
    if let Some(PhysicalChord {
        modifiers,
        key: Some(key),
    }) = PhysicalChord::resolve(combo, &INJECTOR_LAYOUT)
    {
        press_key(&modifiers, key);
    }
}

pub(super) fn hold_keys(keys: &[HeldKey], phase: KeyPhase) {
    if !keys.is_empty() {
        let keys: Vec<_> = keys.iter().copied().map(keycode).collect();
        emit(&held_key_events(&keys, phase));
    }
}

/// MPRIS targets the running media player; XF86 volume keys go to the
/// system mixer (PulseAudio/PipeWire) which is what users expect.
fn dispatch_media(key: MediaKey) {
    match key {
        MediaKey::PlayPause => mpris_command(MprisCommand::PlayPause),
        MediaKey::NextTrack => mpris_command(MprisCommand::Next),
        MediaKey::PrevTrack => mpris_command(MprisCommand::Previous),
        MediaKey::VolumeUp => press_key(&[], KeyCode::KEY_VOLUMEUP),
        MediaKey::VolumeDown => press_key(&[], KeyCode::KEY_VOLUMEDOWN),
        MediaKey::Mute => press_key(&[], KeyCode::KEY_MUTE),
        MediaKey::MicrophoneMute => press_key(&[], KeyCode::KEY_MICMUTE),
    }
}

/// `action` is only used for its label in the "no Linux equivalent" debug log.
fn dispatch_native(action: &Action, native: NativeAction) {
    if hyprland_session() {
        tracing::debug!(
            desktop = std::env::var("XDG_CURRENT_DESKTOP")
                .ok()
                .as_deref()
                .unwrap_or(""),
            "Hyprland native table selected"
        );
        dispatch_hyprland_native(action, native);
        return;
    }
    dispatch_generic_linux_native(action, native);
}

fn dispatch_generic_linux_native(action: &Action, native: NativeAction) {
    match native {
        // GNOME's overlay key toggles the Activities overview on a bare tap;
        // no other tested desktop binds Super alone the same way (KDE opens
        // KRunner), so the key only fires under GNOME. Activities shows every
        // window across every app, not just the frontmost app's — that is
        // MissionControl's contract, not AppExpose's, so AppExpose must not
        // share this arm without its own promised single-app scope.
        NativeAction::MissionControl => {
            if is_kde() {
                kwin_invoke_shortcut("Overview");
            } else {
                gnome_or_skip(action, || press_key(&[], KeyCode::KEY_LEFTMETA));
            }
        }
        // KWin's "Expose windows of current class" effect keeps the
        // single-app scope. GNOME has no stock single-app window-exposé
        // binding (Activities shows every app), so everywhere else skips
        // rather than substitute the wrong scope.
        NativeAction::AppExpose => {
            if is_kde() {
                kwin_invoke_shortcut("ExposeClass");
            } else {
                tracing::debug!(
                    action = action.label(),
                    "no Linux equivalent — action skipped"
                );
            }
        }
        // GNOME's default "Show desktop" keybinding off KDE.
        NativeAction::ShowDesktop => {
            if is_kde() {
                kwin_toggle_show_desktop();
            } else {
                gnome_or_skip(action, || press_combo(&super::parse_shortcut("Super+D")));
            }
        }
        // GNOME's default "Show Applications" keybinding.
        NativeAction::LaunchpadShow => {
            gnome_or_skip(action, || press_combo(&super::parse_shortcut("Super+A")));
        }
        NativeAction::PreviousDesktop => {
            kwin_switch_desktop("previousDesktop").unwrap_or_else(|| {
                press_key(
                    desktop_switch_mods(current_desktop().as_deref()),
                    KeyCode::KEY_LEFT,
                );
            });
        }
        NativeAction::NextDesktop => {
            kwin_switch_desktop("nextDesktop").unwrap_or_else(|| {
                press_key(
                    desktop_switch_mods(current_desktop().as_deref()),
                    KeyCode::KEY_RIGHT,
                );
            });
        }
        NativeAction::LockScreen => lock_screen(),
        NativeAction::Screenshot => press_key(&[], KeyCode::KEY_SYSRQ),
        // Print alone only opens the region selector on GNOME >= 42; other
        // desktops need an extra chord (see `capture_region_mods`).
        NativeAction::CaptureRegion => {
            press_key(
                &capture_region_mods(current_desktop().as_deref()),
                KeyCode::KEY_SYSRQ,
            );
        }
        NativeAction::Sleep => sleep_system(),
    }
}

fn dispatch_hyprland_native(action: &Action, native: NativeAction) {
    match native {
        NativeAction::MissionControl | NativeAction::AppExpose | NativeAction::ShowDesktop => {
            skip_unsupported_native(action);
        }
        NativeAction::LaunchpadShow | NativeAction::PreviousDesktop | NativeAction::NextDesktop => {
            if let Some((helper, fallback)) = hyprland_helper(native) {
                run_helper_or_chord(helper, fallback);
            }
        }
        NativeAction::LockScreen => lock_screen_hyprland(),
        NativeAction::Screenshot | NativeAction::CaptureRegion => {
            press_key(&[], KeyCode::KEY_SYSRQ);
        }
        NativeAction::Sleep => sleep_system(),
    }
}

fn skip_unsupported_native(action: &Action) {
    tracing::debug!(
        action = action.label(),
        "no Linux equivalent — action skipped"
    );
}

/// Gate is the instance signature only — `XDG_CURRENT_DESKTOP` is logged for
/// diagnostics and must not select the table.
fn hyprland_session() -> bool {
    hyprland_session_from_signature(std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref())
}

fn hyprland_session_from_signature(signature: Option<&str>) -> bool {
    signature.is_some_and(|value| !value.is_empty())
}

const HELPER_PREFIXES: [&str; 2] = ["/usr/bin", "/usr/local/bin"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HelperSpec {
    program: &'static str,
    args: &'static [&'static str],
    retry_args: Option<&'static [&'static str]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChordSpec {
    modifiers: &'static [KeyCode],
    key: KeyCode,
}

fn hyprland_helper(native: NativeAction) -> Option<(HelperSpec, ChordSpec)> {
    match native {
        NativeAction::LaunchpadShow => Some((
            HelperSpec {
                program: "omarchy-menu",
                args: &["toggle"],
                retry_args: None,
            },
            ChordSpec {
                modifiers: &[KeyCode::KEY_LEFTMETA],
                key: KeyCode::KEY_SPACE,
            },
        )),
        NativeAction::NextDesktop => Some((
            HelperSpec {
                program: "hyprctl",
                args: &["dispatch", "workspace", "e+1"],
                // A Lua config evaluates `dispatch`'s argument as Lua, so the
                // hyprlang form above fails there.
                retry_args: Some(&["dispatch", r#"hl.dsp.focus({ workspace = "e+1" })"#]),
            },
            ChordSpec {
                modifiers: &[KeyCode::KEY_LEFTMETA],
                key: KeyCode::KEY_TAB,
            },
        )),
        NativeAction::PreviousDesktop => Some((
            HelperSpec {
                program: "hyprctl",
                args: &["dispatch", "workspace", "e-1"],
                retry_args: Some(&["dispatch", r#"hl.dsp.focus({ workspace = "e-1" })"#]),
            },
            ChordSpec {
                modifiers: &[KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTSHIFT],
                key: KeyCode::KEY_TAB,
            },
        )),
        _ => None,
    }
}

fn hyprland_lock_helper() -> HelperSpec {
    HelperSpec {
        program: "omarchy-system-lock",
        args: &[],
        retry_args: None,
    }
}

fn hyprland_lock_fallback_chord() -> ChordSpec {
    ChordSpec {
        modifiers: &[KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTCTRL],
        key: KeyCode::KEY_L,
    }
}

fn generic_linux_lock_fallback_chord() -> ChordSpec {
    ChordSpec {
        modifiers: &[KeyCode::KEY_LEFTMETA],
        key: KeyCode::KEY_L,
    }
}

fn run_helper_or_chord(helper: HelperSpec, fallback: ChordSpec) {
    if run_fixed_argv(helper, fallback) {
        return;
    }
    press_key(fallback.modifiers, fallback.key);
}

/// Never searches `PATH` and never shells out through `/bin/sh -c` (that path
/// is only for user `RunShellCommand`). A concurrent request uses its keyboard
/// fallback instead of creating another process.
fn run_fixed_argv(helper: HelperSpec, fallback: ChordSpec) -> bool {
    let program = helper.program;
    let Some(path) = resolve_allowlisted(program) else {
        tracing::debug!(
            program,
            "Hyprland helper not in an allowlisted directory — using chord fallback"
        );
        return false;
    };
    if HELPER_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        tracing::debug!(
            program,
            "Hyprland helper already in flight — using chord fallback"
        );
        return false;
    }
    match Command::new(&path).args(helper.args).spawn() {
        Ok(child) => {
            std::thread::spawn(move || {
                if !wait_with_retry(child, &path, helper.retry_args) {
                    press_key(fallback.modifiers, fallback.key);
                }
                HELPER_IN_FLIGHT.store(false, Ordering::Release);
            });
            true
        }
        Err(error) => {
            HELPER_IN_FLIGHT.store(false, Ordering::Release);
            tracing::warn!(
                program = %path.display(),
                %error,
                "failed to spawn Hyprland helper — using chord fallback"
            );
            false
        }
    }
}

const HELPER_TIMEOUT: Duration = Duration::from_secs(2);
static HELPER_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn wait_with_retry(child: Child, path: &Path, retry_args: Option<&[&str]>) -> bool {
    wait_for_helper(child)
        || retry_args.is_some_and(|args| {
            Command::new(path)
                .args(args)
                .spawn()
                .is_ok_and(wait_for_helper)
        })
}

fn wait_for_helper(mut child: Child) -> bool {
    let deadline = Instant::now() + HELPER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break true,
            Ok(Some(status)) => {
                tracing::debug!(
                    %status,
                    "Hyprland helper exited unsuccessfully"
                );
                break false;
            }
            Ok(None) if Instant::now() >= deadline => {
                tracing::warn!("Hyprland helper timed out");
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed while waiting for Hyprland helper"
                );
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    }
}

fn resolve_allowlisted(name: &str) -> Option<PathBuf> {
    resolve_allowlisted_under(name, &HELPER_PREFIXES)
}

fn resolve_allowlisted_under(name: &str, prefixes: &[&str]) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return None;
    }
    prefixes
        .iter()
        .map(|prefix| Path::new(prefix).join(name))
        .find(|path| path.is_file())
}

/// Super-based bindings vary by desktop, so every other desktop skips.
fn gnome_or_skip(action: &Action, press: impl FnOnce()) {
    if is_gnome() {
        press();
    } else {
        tracing::debug!(
            action = action.label(),
            "no Linux equivalent — action skipped"
        );
    }
}

fn is_gnome() -> bool {
    desktop_is_gnome(std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default())
}

/// Takes the desktop string instead of reading the process environment, so
/// tests can drive it without `std::env::set_var`, which cannot be scoped to
/// just this test: the process environment is process-wide, and a private
/// test-only mutex only serializes callers that take it, not every other reader
/// (including `is_gnome` itself, called from unrelated code running
/// concurrently).
fn desktop_is_gnome(current_desktop: impl AsRef<str>) -> bool {
    current_desktop.as_ref().to_lowercase().contains("gnome")
}

fn dispatch_scroll(direction: ScrollDirection) {
    post_scroll(action_scroll(direction));
}

fn action_scroll(direction: ScrollDirection) -> ScrollDelta {
    let (x, y) = direction.components(3);
    ScrollDelta::wheel_ticks(f64::from(x), f64::from(y))
}

pub(super) fn run_apple_script(_src: &str) {
    tracing::warn!("RunAppleScript is only supported on macOS");
}

pub(super) fn run_shell_command(cmd: &str) {
    let mut program = super::detach::user_program("/bin/sh");
    program.arg("-c").arg(cmd);
    super::detach::run_script(program, "shell command");
}

/// Error output for a program the agent starts, and where to read it: a
/// journal stream of its own, tagged `openlogi-run`. journald holds the other
/// end, so the stream outlives the agent, and the program's output is no
/// longer filed under the agent's name. Without journald it is the agent's
/// own stderr, as before.
pub(super) fn error_output() -> (Stdio, &'static str) {
    match journal_stream("openlogi-run") {
        Ok(stream) => (Stdio::from(stream), "journalctl --user -t openlogi-run"),
        Err(error) => {
            tracing::debug!(%error, "no journal stream for a started program");
            (Stdio::inherit(), "the agent's stderr")
        }
    }
}

/// A journald stdout stream tagged `identifier`: what `sd_journal_stream_fd`
/// opens, a connection to journald's stream socket that starts with the
/// stream's settings, one per line: identifier, unit (none), priority (info),
/// level prefix, and forwarding to syslog, kmsg and the console (all off).
fn journal_stream(identifier: &str) -> io::Result<std::os::fd::OwnedFd> {
    use std::io::Write as _;

    let stream = std::os::unix::net::UnixStream::connect("/run/systemd/journal/stdout")?;
    stream.shutdown(std::net::Shutdown::Read)?;
    (&stream).write_all(format!("{identifier}\n\n6\n0\n0\n0\n0\n").as_bytes())?;
    Ok(stream.into())
}

/// Whether this process runs as a systemd user service, per the
/// `/proc/self/cgroup` text `cgroup`. Stopping such a service kills every
/// process left in its cgroup, so a program the agent starts needs a scope of
/// its own there.
fn runs_as_user_service(cgroup: &str) -> bool {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .is_some_and(|path| {
            let mut segments = path.trim_end().rsplit('/');
            let unit = segments.next().unwrap_or_default();
            unit.ends_with(".service") && segments.any(|segment| segment.starts_with("user@"))
        })
}

static RUNS_AS_USER_SERVICE: LazyLock<bool> = LazyLock::new(|| {
    std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|cgroup| runs_as_user_service(&cgroup))
});

/// How long the `StartTransientUnit` call may take. The wait for systemd to
/// move the program then runs to the request's deadline.
const SCOPE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a program waits at the gate for its scope, whatever the bus
/// does. Past it the program runs where it is.
const SCOPE_WAIT: Duration = Duration::from_secs(2);

static NEXT_SCOPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the scope worker is doing. The worker is its only writer; a spawn
/// reads it to decide whether a handshake is worth waiting for.
#[derive(Debug, Default)]
struct ScopeWorker {
    /// The deadline of the request the worker is on, if any.
    on_request_until: Option<Instant>,
}

impl ScopeWorker {
    /// The worker took up a request whose program waits until `deadline`.
    fn begin(&mut self, deadline: Instant) {
        self.on_request_until = Some(deadline);
    }

    /// The worker finished its request.
    fn end(&mut self) {
        self.on_request_until = None;
    }

    /// Whether a program starting at `now` should skip the handshake: the
    /// worker is still on a request whose program has stopped waiting, so a
    /// new request would only time out behind it. Derived on every read, so
    /// it ends the moment the worker finishes, and nothing can latch it.
    fn stalled(&self, now: Instant) -> bool {
        self.on_request_until.is_some_and(|until| now >= until)
    }
}

static SCOPE_STATE: Mutex<ScopeWorker> = Mutex::new(ScopeWorker {
    on_request_until: None,
});

fn scope_state() -> std::sync::MutexGuard<'static, ScopeWorker> {
    SCOPE_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One program waiting at the gate for its scope.
struct ScopeRequest {
    pid: u32,
    program: std::ffi::OsString,
    /// When the program stops waiting; the worker skips a request past it.
    deadline: Instant,
    done: mpsc::Sender<()>,
}

/// The one thread that talks to systemd about scopes. It owns the session
/// bus connection, made on its first request, so neither connecting nor a
/// call can hold a spawn: a requester waits [`SCOPE_WAIT`] at most, and a
/// wedged bus holds this one thread, not one per program.
static SCOPE_WORKER: LazyLock<Option<mpsc::Sender<ScopeRequest>>> = LazyLock::new(|| {
    let (requests, queue) = mpsc::channel();
    std::thread::Builder::new()
        .name("openlogi-scopes".into())
        .spawn(move || serve_scopes(&queue))
        .map_err(|error| tracing::warn!(%error, "no thread for program scopes"))
        .ok()
        .map(|_| requests)
});

fn serve_scopes(queue: &mpsc::Receiver<ScopeRequest>) {
    let mut bus: Option<DbusConn> = None;
    for request in queue {
        if Instant::now() >= request.deadline {
            // Its program already went on without a scope.
            continue;
        }
        scope_state().begin(request.deadline);
        if bus.is_none() {
            bus = zbus::blocking::connection::Builder::session()
                .and_then(|builder| builder.method_timeout(SCOPE_TIMEOUT).build())
                .map_err(|e| {
                    tracing::warn!("D-Bus session bus unavailable for program scopes: {e}");
                })
                .ok();
        }
        // Connecting may have taken past the deadline: the program has
        // gone on, and its pid must not be moved after the fact.
        let result = if Instant::now() >= request.deadline {
            Err("the program stopped waiting before the bus answered".to_owned())
        } else {
            bus.as_ref().map_or_else(
                || Err("no D-Bus session bus".to_owned()),
                |bus| start_scope(bus, request.pid, &request.program, request.deadline),
            )
        };
        scope_state().end();
        if let Err(error) = result {
            tracing::warn!(
                pid = request.pid,
                program = %request.program.to_string_lossy(),
                %error,
                "could not give a started program a scope of its own; it stops with the agent"
            );
        }
        let _ = request.done.send(());
    }
}

/// Spawn a user program so that nothing of the agent's reaches it.
///
/// In the forked child, before `exec`:
///
/// - every descriptor past stdio is marked close-on-exec, so one a library
///   opened without the flag does not leak into the program. Marked, not
///   closed: std reports a failed `exec` over a close-on-exec pipe of its
///   own, which must stay open until the `exec`;
/// - when the agent runs as a user service, the child reports its pid and
///   waits until a helper thread has moved it into a scope of its own
///   ([`ScopeEntry`]). Everything the program forks, from its first
///   instruction on, is then born in that scope.
///
/// The hook then makes the `exec` itself with `execve` and returns its
/// error, so `spawn` reports the kernel's own verdict on the program. std's
/// `exec` after a `pre_exec` hook is `execvp`, and glibc's `execvp` runs a
/// file the kernel refuses with `ENOEXEC` under `/bin/sh` instead of
/// failing: a data file with an execute bit would then "start", and the
/// caller would never fall through to the opener.
#[expect(
    unsafe_code,
    reason = "pre_exec is unsafe; the hook marks descriptors close-on-exec, runs the scope handshake and execs"
)]
pub(super) fn spawn_user_program(command: &mut Command) -> io::Result<Child> {
    let image = ExecImage::new(command)?;
    let entry = if *RUNS_AS_USER_SERVICE && !scope_state().stalled(Instant::now()) {
        ScopeEntry::prepare(command.get_program())
            .map_err(|error| {
                tracing::warn!(%error, "no scope for a started program; it stops with the agent");
            })
            .ok()
    } else {
        None
    };
    let gate = entry.as_ref().map(ScopeEntry::fds);
    // SAFETY: the closure runs in the forked child between `fork` and
    // `exec`, where only async-signal-safe calls are allowed. It makes only
    // the `close_range`, `close`, `getpid`, `write`, `read` and `execve`
    // system calls and reads `errno`; it allocates nothing and takes no lock.
    // The pointers `execve` gets come from `image`, which the closure owns.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, move || {
            // Capture the whole image, which is `Send` and `Sync`, rather
            // than its pointer fields one by one.
            let image = &image;
            // Linux 5.11 and later; an older kernel refuses it, which leaves
            // std's own close-on-exec descriptors as the only guard.
            libc::syscall(
                libc::SYS_close_range,
                3_u32,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            );
            if let Some((child_end, agent_end)) = gate {
                // The fork copied the agent's end too. Closed here, it is
                // the helper's alone, and the read below ends if the helper
                // or the agent dies before answering.
                libc::close(agent_end);
                let pid = std::process::id().to_ne_bytes();
                let sent =
                    retry_interrupted(|| libc::write(child_end, pid.as_ptr().cast(), pid.len()));
                // A helper that got the pid answers with one byte, or ends
                // the stream when it gives up; either way the child goes on.
                if sent == 4 {
                    let mut release = [0_u8; 1];
                    retry_interrupted(|| libc::read(child_end, release.as_mut_ptr().cast(), 1));
                }
            }
            libc::execve(
                image.path.as_ptr(),
                image.argv.as_ptr(),
                image.envp.as_ptr(),
            );
            // Only a failed `execve` returns; std hands its error to `spawn`.
            Err(io::Error::last_os_error())
        });
    }
    let spawned = command.spawn();
    if let Some(entry) = entry {
        entry.finish();
    }
    spawned
}

/// What `execve` needs for a command, built before the fork because the
/// forked child must not allocate: the program's path, and its argument and
/// environment vectors, each ending in a null pointer.
///
/// It reads the command through `Command`'s getters, which cannot see
/// everything a `Command` may hold, so these are not honoured: `env_clear`,
/// an `arg0` (`argv[0]` is always the program as named), and a `PATH` set
/// with `env` (a bare name is looked up on the agent's `PATH`). The lookup
/// takes the first file on `PATH` with any execute bit, where `execvp`
/// would also skip one this user may not run. No caller in this crate does
/// any of that; a debug build checks the `PATH` case.
struct ExecImage {
    path: std::ffi::CString,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
    /// The strings `argv` and `envp` point into. A `CString` keeps its bytes
    /// on the heap, so moving this vector moves none of them.
    _strings: Vec<std::ffi::CString>,
}

#[expect(
    unsafe_code,
    reason = "ExecImage's pointers point into its own strings"
)]
// SAFETY: the raw pointers point into `CString`s the same value owns and
// never mutates, so sending it is no different from sending those strings.
unsafe impl Send for ExecImage {}

#[expect(
    unsafe_code,
    reason = "ExecImage's pointers point into its own strings"
)]
// SAFETY: as for `Send`: nothing in an `ExecImage` is mutated after `new`.
unsafe impl Sync for ExecImage {}

impl ExecImage {
    fn new(command: &Command) -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt as _;

        let c_string = |text: &std::ffi::OsStr| {
            std::ffi::CString::new(text.as_bytes()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a program, argument or environment variable holds a nul byte",
                )
            })
        };
        let program = command.get_program();
        debug_assert!(
            command.get_envs().all(|(key, _)| key != "PATH"),
            "a PATH set on the command is not used to find the program"
        );
        let path = if program.as_bytes().contains(&b'/') {
            c_string(program)?
        } else {
            let found = program
                .to_str()
                .and_then(on_path)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            c_string(found.as_os_str())?
        };

        let mut strings = std::iter::once(program)
            .chain(command.get_args())
            .map(c_string)
            .collect::<io::Result<Vec<_>>>()?;
        let arg_count = strings.len();
        let mut environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> =
            std::env::vars_os().collect();
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => environment.insert(key.to_owned(), value.to_owned()),
                None => environment.remove(key),
            };
        }
        for (key, value) in environment {
            let mut entry = key;
            entry.push("=");
            entry.push(value);
            strings.push(c_string(&entry)?);
        }

        let pointers: Vec<*const libc::c_char> = strings.iter().map(|s| s.as_ptr()).collect();
        let (arg_pointers, env_pointers) = pointers.split_at(arg_count);
        let terminated = |part: &[*const libc::c_char]| {
            part.iter()
                .copied()
                .chain(std::iter::once(std::ptr::null()))
                .collect()
        };
        Ok(Self {
            path,
            argv: terminated(arg_pointers),
            envp: terminated(env_pointers),
            _strings: strings,
        })
    }
}

/// Repeat a system call while a signal interrupts it.
fn retry_interrupted(mut call: impl FnMut() -> isize) -> isize {
    loop {
        let result = call();
        if result >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return result;
        }
    }
}

/// The agent's half of the handshake that moves a starting program into a
/// scope of its own before it runs: a socket pair whose child end the forked
/// child reports its pid on, and the helper thread that answers it.
struct ScopeEntry {
    child_end: std::os::unix::net::UnixStream,
    /// The helper's end, by number only: the forked child closes its copy.
    /// The helper holds it open until the spawn has returned.
    agent_fd: std::os::fd::RawFd,
    helper: std::thread::JoinHandle<()>,
}

impl ScopeEntry {
    fn prepare(program: &std::ffi::OsStr) -> io::Result<Self> {
        use std::os::fd::AsRawFd as _;

        let (agent_end, child_end) = std::os::unix::net::UnixStream::pair()?;
        let agent_fd = agent_end.as_raw_fd();
        let program = program.to_owned();
        let helper = std::thread::Builder::new()
            .name("openlogi-scope".into())
            .spawn(move || serve_scope(&agent_end, program))?;
        Ok(Self {
            child_end,
            agent_fd,
            helper,
        })
    }

    /// The child's end and the agent's end, for the forked child.
    fn fds(&self) -> (std::os::fd::RawFd, std::os::fd::RawFd) {
        use std::os::fd::AsRawFd as _;
        (self.child_end.as_raw_fd(), self.agent_fd)
    }

    /// Once the spawn has returned: close the agent's copy of the child's
    /// end, so a spawn that never forked ends the helper's read, and wait for
    /// the helper. A child that ran has already been answered.
    fn finish(self) {
        drop(self.child_end);
        let _ = self.helper.join();
    }
}

/// Answer one child at the gate: read its pid, ask the scope worker for a
/// scope, and release the child once the worker is done or [`SCOPE_WAIT`]
/// has passed, whichever comes first.
fn serve_scope(agent_end: &std::os::unix::net::UnixStream, program: std::ffi::OsString) {
    use std::io::{Read as _, Write as _};

    let mut pid = [0_u8; 4];
    if (&*agent_end).read_exact(&mut pid).is_err() {
        // No child reached the handshake: the spawn failed before `fork`.
        return;
    }
    let pid = u32::from_ne_bytes(pid);
    if let Some(worker) = SCOPE_WORKER.as_ref() {
        let (done, finished) = mpsc::channel();
        let deadline = Instant::now() + SCOPE_WAIT;
        let request = ScopeRequest {
            pid,
            program,
            deadline,
            done,
        };
        if worker.send(request).is_ok()
            && finished
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_err()
        {
            tracing::warn!(
                pid,
                "systemd gave no scope in time; the program starts without one"
            );
        }
    }
    let _ = (&*agent_end).write_all(&[1]);
}

/// Put `pid` into a new transient scope under `app.slice`, as a desktop
/// launcher does, and wait until systemd has moved it there, giving up at
/// `deadline`, when the program stops waiting for it.
fn start_scope(
    bus: &DbusConn,
    pid: u32,
    program: &std::ffi::OsStr,
    deadline: Instant,
) -> Result<(), String> {
    use zbus::zvariant::Value;

    let unit = format!(
        "app-openlogi-{pid}-{}-{}.scope",
        std::process::id(),
        NEXT_SCOPE.fetch_add(1, Ordering::Relaxed)
    );
    let properties: Vec<(&str, Value<'_>)> = vec![
        ("PIDs", Value::from(vec![pid])),
        ("Slice", Value::from("app.slice")),
        ("CollectMode", Value::from("inactive-or-failed")),
        (
            "Description",
            Value::from(format!(
                "Started by OpenLogi: {}",
                program.to_string_lossy()
            )),
        ),
    ];
    let aux: Vec<(&str, Vec<(&str, Value<'_>)>)> = Vec::new();
    bus.call_method(
        Some("org.freedesktop.systemd1"),
        "/org/freedesktop/systemd1",
        Some("org.freedesktop.systemd1.Manager"),
        "StartTransientUnit",
        &(unit.as_str(), "fail", properties, aux),
    )
    .map_err(|error| error.to_string())?;
    // The call returns once the start job is queued; the move happens when
    // the job runs, and the child must not run before it.
    let cgroup = format!("/proc/{pid}/cgroup");
    let suffix = format!("/{unit}");
    loop {
        match std::fs::read_to_string(&cgroup) {
            Ok(text) if text.lines().any(|line| line.trim_end().ends_with(&suffix)) => {
                return Ok(());
            }
            Ok(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            Ok(_) => return Err(format!("not moved into {unit} before the program went on")),
            Err(error) => return Err(format!("cannot read {cgroup}: {error}")),
        }
    }
}

/// Hand `target` to the desktop's opener, `xdg-open`, started like any other
/// user program. `false` when `xdg-open` cannot start, so the caller falls
/// back to the `opener` crate's bundled copy.
pub(super) fn open_with_desktop(target: &str) -> bool {
    let mut program = super::detach::user_program("xdg-open");
    program.arg(target);
    match super::detach::launch(program, "opener") {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(%error, "xdg-open could not start");
            false
        }
    }
}

/// `/dev/uinput` creation is synchronous, but udev, libinput, and the display
/// server noticing the new event node and opening it are not — and an evdev
/// reader never sees events written before it opens the device. Emitting the
/// very first action right after creation races that pickup and is silently
/// dropped, with every later action working once the display server has
/// caught up (#1800).
const UINPUT_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

static VIRTUAL_INPUT: LazyLock<Option<Mutex<VirtualDevice>>> = LazyLock::new(|| {
    let device = build()
        .map_err(|e| tracing::warn!("failed to create uinput action device: {e}"))
        .ok()?;
    std::thread::sleep(UINPUT_SETTLE);
    Some(Mutex::new(device))
});

/// The layout every chord is resolved with.
pub(super) const INJECTOR_LAYOUT: InjectorLayout<SessionLayout> = InjectorLayout {
    create_injector: || {
        LazyLock::force(&VIRTUAL_INPUT);
    },
    session: SessionLayout,
};

#[rustfmt::skip]
const KEY_CAPABILITIES: &[KeyCode] = &[
    KeyCode::KEY_A, KeyCode::KEY_B, KeyCode::KEY_C, KeyCode::KEY_D,
    KeyCode::KEY_E, KeyCode::KEY_F, KeyCode::KEY_G, KeyCode::KEY_H,
    KeyCode::KEY_I, KeyCode::KEY_J, KeyCode::KEY_K, KeyCode::KEY_L,
    KeyCode::KEY_M, KeyCode::KEY_N, KeyCode::KEY_O, KeyCode::KEY_P,
    KeyCode::KEY_Q, KeyCode::KEY_R, KeyCode::KEY_S, KeyCode::KEY_T,
    KeyCode::KEY_U, KeyCode::KEY_V, KeyCode::KEY_W, KeyCode::KEY_X,
    KeyCode::KEY_Y, KeyCode::KEY_Z,
    KeyCode::KEY_0, KeyCode::KEY_1, KeyCode::KEY_2, KeyCode::KEY_3,
    KeyCode::KEY_4, KeyCode::KEY_5, KeyCode::KEY_6, KeyCode::KEY_7,
    KeyCode::KEY_8, KeyCode::KEY_9,
    KeyCode::KEY_MINUS,      KeyCode::KEY_EQUAL,   KeyCode::KEY_LEFTBRACE,
    KeyCode::KEY_RIGHTBRACE, KeyCode::KEY_BACKSLASH, KeyCode::KEY_SEMICOLON,
    KeyCode::KEY_APOSTROPHE, KeyCode::KEY_GRAVE,   KeyCode::KEY_COMMA,
    KeyCode::KEY_DOT,        KeyCode::KEY_SLASH,     KeyCode::KEY_102ND,
    KeyCode::KEY_RO,         KeyCode::KEY_YEN,
    KeyCode::KEY_LEFT,  KeyCode::KEY_RIGHT, KeyCode::KEY_UP,       KeyCode::KEY_DOWN,
    KeyCode::KEY_HOME,  KeyCode::KEY_END,   KeyCode::KEY_PAGEUP,   KeyCode::KEY_PAGEDOWN,
    KeyCode::KEY_TAB,   KeyCode::KEY_ENTER, KeyCode::KEY_BACKSPACE, KeyCode::KEY_DELETE,
    KeyCode::KEY_ESC,   KeyCode::KEY_SPACE, KeyCode::KEY_INSERT,
    KeyCode::KEY_KP0, KeyCode::KEY_KP1, KeyCode::KEY_KP2, KeyCode::KEY_KP3,
    KeyCode::KEY_KP4, KeyCode::KEY_KP5, KeyCode::KEY_KP6, KeyCode::KEY_KP7,
    KeyCode::KEY_KP8, KeyCode::KEY_KP9,
    KeyCode::KEY_KPSLASH, KeyCode::KEY_KPASTERISK, KeyCode::KEY_KPMINUS, KeyCode::KEY_KPPLUS,
    KeyCode::KEY_KPENTER, KeyCode::KEY_KPDOT,      KeyCode::KEY_KPEQUAL,
    KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTSHIFT, KeyCode::KEY_LEFTALT, KeyCode::KEY_LEFTMETA,
    KeyCode::KEY_RIGHTALT, KeyCode::KEY_CAPSLOCK, KeyCode::KEY_RIGHTCTRL,
    KeyCode::KEY_RIGHTMETA, KeyCode::KEY_COMPOSE,
    KeyCode::KEY_F1,  KeyCode::KEY_F2,  KeyCode::KEY_F3,  KeyCode::KEY_F4,
    KeyCode::KEY_F5,  KeyCode::KEY_F6,  KeyCode::KEY_F7,  KeyCode::KEY_F8,
    KeyCode::KEY_F9,  KeyCode::KEY_F10, KeyCode::KEY_F11, KeyCode::KEY_F12,
    KeyCode::KEY_F13, KeyCode::KEY_F14, KeyCode::KEY_F15, KeyCode::KEY_F16,
    KeyCode::KEY_F17, KeyCode::KEY_F18, KeyCode::KEY_F19, KeyCode::KEY_F20,
    KeyCode::KEY_SYSRQ,
    KeyCode::KEY_PLAYPAUSE, KeyCode::KEY_NEXTSONG, KeyCode::KEY_PREVIOUSSONG,
    KeyCode::KEY_VOLUMEUP,  KeyCode::KEY_VOLUMEDOWN, KeyCode::KEY_MUTE, KeyCode::KEY_MICMUTE,
    // The extra buttons must be registered here or the kernel silently drops
    // their events.
    KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE,
    KeyCode::BTN_SIDE, KeyCode::BTN_EXTRA, KeyCode::BTN_FORWARD,
    KeyCode::BTN_BACK, KeyCode::BTN_TASK,  BTN_9,
];

fn build() -> io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::default();
    for &k in KEY_CAPABILITIES {
        keys.insert(k);
    }

    // Only scroll axes: the device never emits cursor movement, so leaving
    // out REL_X/REL_Y keeps libinput from classifying it as a pointer —
    // which can otherwise cause injected key/wheel events to be grabbed by
    // pointer-grabbing X11 clients or routed oddly by some Wayland compositors.
    let mut axes = AttributeSet::<RelativeAxisCode>::default();
    for a in [
        RelativeAxisCode::REL_WHEEL,
        RelativeAxisCode::REL_HWHEEL,
        RelativeAxisCode::REL_WHEEL_HI_RES,
        RelativeAxisCode::REL_HWHEEL_HI_RES,
    ] {
        axes.insert(a);
    }

    crate::uinput::builder(crate::uinput::Device::ActionInjector)?
        .with_keys(&keys)?
        .with_relative_axes(&axes)?
        .build()
}

fn emit(events: &[InputEvent]) {
    if let Some(m) = &*VIRTUAL_INPUT {
        if let Ok(mut guard) = m.lock() {
            if let Err(e) = guard.emit(events) {
                tracing::warn!("uinput action emit failed: {e}");
            }
        } else {
            tracing::warn!("uinput action device mutex poisoned");
        }
    } else {
        // Device creation failed at init; already logged once in LazyLock.
        tracing::debug!("uinput action device unavailable — action skipped");
    }
}

fn syn() -> InputEvent {
    InputEvent::new(EventType::SYNCHRONIZATION.0, 0, 0)
}

fn key_ev(code: KeyCode, value: i32) -> InputEvent {
    InputEvent::new(EventType::KEY.0, code.0, value)
}

fn rel_ev(axis: RelativeAxisCode, value: i32) -> InputEvent {
    InputEvent::new(EventType::RELATIVE.0, axis.0, value)
}

/// Separate SYN frames give the kernel distinct timestamps for press and
/// release, which matches what the kernel `uinput` docs show and avoids
/// toolkits treating a zero-duration event as invalid.
///
/// A key a held chord keeps down on the device gets neither edge. The kernel
/// drops the repeated press, but the release would lift the key while that chord
/// is still held (#2413).
fn press_key(mods: &[KeyCode], key: KeyCode) {
    super::with_held_output(|held| {
        let Some(mods) = unheld_press(mods, key, held) else {
            tracing::debug!(?key, "a held shortcut keeps this key down — press ignored");
            return;
        };
        emit(&key_phase_events(&mods, key, KeyPhase::Down));
        emit(&key_phase_events(&mods, key, KeyPhase::Up));
    });
}

/// The modifiers to press with `key`; `None` when `key` itself is held.
fn unheld_press(mods: &[KeyCode], key: KeyCode, held: &HeldOutput) -> Option<Vec<KeyCode>> {
    let free = |code: &KeyCode| !held.owners.keys().any(|&owned| keycode(owned) == *code);
    free(&key).then(|| mods.iter().copied().filter(free).collect())
}

/// Up order is the exact reverse of down order, so the ordinary key never
/// escapes as an unmodified release.
fn key_phase_events(mods: &[KeyCode], key: KeyCode, phase: KeyPhase) -> Vec<InputEvent> {
    let mut keys = Vec::with_capacity(mods.len() + 1);
    keys.extend_from_slice(mods);
    keys.push(key);
    held_key_events(&keys, phase)
}

fn held_key_events(keys: &[KeyCode], phase: KeyPhase) -> Vec<InputEvent> {
    let mut events = Vec::with_capacity(keys.len() + 1);
    match phase {
        KeyPhase::Down => {
            events.extend(keys.iter().map(|key| key_ev(*key, 1)));
        }
        KeyPhase::Up => {
            events.extend(keys.iter().rev().map(|key| key_ev(*key, 0)));
        }
    }
    events.push(syn());
    events
}

pub(super) fn post_mouse_edge(button: MouseButton, phase: KeyPhase) {
    emit(&mouse_edge_events(button, phase));
}

fn mouse_edge_events(button: MouseButton, phase: KeyPhase) -> Vec<InputEvent> {
    held_key_events(&[mouse_button_code(button)], phase)
}

pub(super) fn post_scroll(delta: ScrollDelta) {
    let ScrollDelta::WheelTicks { .. } = delta else {
        tracing::debug!("pixel scroll output is unsupported on Linux");
        return;
    };
    let Ok(mut output) = SCROLL_OUTPUT.lock() else {
        tracing::warn!("Linux scroll quantizer mutex poisoned");
        return;
    };
    let events = scroll_events(&mut output, delta);
    drop(output);
    if !events.is_empty() {
        emit(&events);
    }
}

fn scroll_events(output: &mut ScrollOutput, delta: ScrollDelta) -> Vec<InputEvent> {
    let high_resolution = output
        .high_resolution
        .quantize(delta, HIGH_RES_UNITS_PER_TICK);
    let legacy = output.legacy.quantize(delta, 1.0);
    let mut events = Vec::with_capacity(5);
    push_scroll_axes(
        &mut events,
        high_resolution,
        RelativeAxisCode::REL_HWHEEL_HI_RES,
        RelativeAxisCode::REL_WHEEL_HI_RES,
    );
    push_scroll_axes(
        &mut events,
        legacy,
        RelativeAxisCode::REL_HWHEEL,
        RelativeAxisCode::REL_WHEEL,
    );
    if !events.is_empty() {
        events.push(syn());
    }
    events
}

fn push_scroll_axes(
    events: &mut Vec<InputEvent>,
    delta: QuantizedScroll,
    horizontal: RelativeAxisCode,
    vertical: RelativeAxisCode,
) {
    if delta.x != 0 {
        events.push(rel_ev(horizontal, delta.x));
    }
    if delta.y != 0 {
        events.push(rel_ev(vertical, delta.y));
    }
}

/// `None` also when the node hasn't appeared yet (udev typically creates it
/// within a few milliseconds of the `ioctl`).
pub(super) fn device_node() -> Option<std::path::PathBuf> {
    // Touch the LazyLock to force initialisation.
    let _ = &*VIRTUAL_INPUT;
    // Give udev a moment to create the /dev node.
    std::thread::sleep(std::time::Duration::from_millis(150));
    if let Some(m) = &*VIRTUAL_INPUT
        && let Ok(mut guard) = m.lock()
    {
        return guard.enumerate_dev_nodes_blocking().ok()?.flatten().next();
    }
    None
}

/// The keys that type a chord, from one look at the user's keyboard layout: a
/// second look could find another layout.
#[derive(Debug, Default, PartialEq, Eq)]
struct PhysicalChord {
    /// The chord's own modifiers, then the ones the layout needs to type its
    /// character: AZERTY types `/` with Shift, QWERTZ types `[` with `AltGr`.
    modifiers: Vec<KeyCode>,
    /// `None` when the usage has no Linux mapping.
    key: Option<KeyCode>,
}

impl PhysicalChord {
    /// Keys a layout never moves, and characters it does not type, keep their US
    /// position. `None` when the chord needs a layout nobody has reported: a
    /// guess could send another shortcut, as Ctrl+W for Undo on AZERTY.
    fn resolve(combo: &KeyCombo, layout: &impl LayoutLookup) -> Option<Self> {
        let mut modifiers: Vec<_> = super::held_keys_for_modifiers(combo.modifiers())
            .into_iter()
            .map(keycode)
            .collect();
        let usage = combo.key();
        let key = match usage.ascii_char().map(|ch| layout.layout_key(ch)) {
            Some(Ok(key)) => key,
            None => None,
            Some(Err(LayoutUnknown)) => {
                tracing::warn!("keyboard layout unknown — shortcut not sent");
                return None;
            }
        };
        let Some(key) = key else {
            let key = hid_usage_to_linux(usage.code());
            if key.is_none() {
                tracing::warn!(
                    usage = usage.code(),
                    "shortcut usage has no Linux mapping — key ignored"
                );
            }
            return Some(Self { modifiers, key });
        };
        for modifier in key.modifiers {
            if !modifiers.contains(&modifier) {
                modifiers.push(modifier);
            }
        }
        Some(Self {
            modifiers,
            key: Some(key.code),
        })
    }
}

pub(super) fn held_chord(
    combo: &KeyCombo,
    keys: HeldKeys,
    layout: &impl LayoutLookup,
) -> HeldChordKind {
    let chord = PhysicalChord::resolve(combo, layout).unwrap_or_default();
    let key = chord.key.map(held_key);
    let mut held: Vec<_> = chord.modifiers.into_iter().map(held_key).collect();
    match keys {
        HeldKeys::WholeChord => {
            held.extend(key);
            HeldChordKind::Chord { held, tap: None }
        }
        HeldKeys::ModifiersOnly => HeldChordKind::Chord { held, tap: key },
    }
}

/// The inverse of [`keycode`], so a key has one owner however a chord came to
/// press it. A layout can make left Alt or the logo key its `AltGr`.
fn held_key(code: KeyCode) -> HeldKey {
    match code {
        KeyCode::KEY_LEFTCTRL => HeldKey::Control,
        KeyCode::KEY_LEFTSHIFT => HeldKey::Shift,
        KeyCode::KEY_LEFTALT => HeldKey::Alt,
        KeyCode::KEY_LEFTMETA => HeldKey::Super,
        code => HeldKey::Key(code),
    }
}

fn keycode(key: HeldKey) -> KeyCode {
    match key {
        HeldKey::Control => KeyCode::KEY_LEFTCTRL,
        HeldKey::Shift => KeyCode::KEY_LEFTSHIFT,
        HeldKey::Alt => KeyCode::KEY_LEFTALT,
        HeldKey::Super => KeyCode::KEY_LEFTMETA,
        HeldKey::Key(code) => code,
    }
}

fn hid_usage_to_linux(usage: u8) -> Option<KeyCode> {
    const LETTERS: [KeyCode; 26] = [
        KeyCode::KEY_A,
        KeyCode::KEY_B,
        KeyCode::KEY_C,
        KeyCode::KEY_D,
        KeyCode::KEY_E,
        KeyCode::KEY_F,
        KeyCode::KEY_G,
        KeyCode::KEY_H,
        KeyCode::KEY_I,
        KeyCode::KEY_J,
        KeyCode::KEY_K,
        KeyCode::KEY_L,
        KeyCode::KEY_M,
        KeyCode::KEY_N,
        KeyCode::KEY_O,
        KeyCode::KEY_P,
        KeyCode::KEY_Q,
        KeyCode::KEY_R,
        KeyCode::KEY_S,
        KeyCode::KEY_T,
        KeyCode::KEY_U,
        KeyCode::KEY_V,
        KeyCode::KEY_W,
        KeyCode::KEY_X,
        KeyCode::KEY_Y,
        KeyCode::KEY_Z,
    ];
    const DIGITS: [KeyCode; 10] = [
        KeyCode::KEY_1,
        KeyCode::KEY_2,
        KeyCode::KEY_3,
        KeyCode::KEY_4,
        KeyCode::KEY_5,
        KeyCode::KEY_6,
        KeyCode::KEY_7,
        KeyCode::KEY_8,
        KeyCode::KEY_9,
        KeyCode::KEY_0,
    ];
    const FUNCTIONS: [KeyCode; 20] = [
        KeyCode::KEY_F1,
        KeyCode::KEY_F2,
        KeyCode::KEY_F3,
        KeyCode::KEY_F4,
        KeyCode::KEY_F5,
        KeyCode::KEY_F6,
        KeyCode::KEY_F7,
        KeyCode::KEY_F8,
        KeyCode::KEY_F9,
        KeyCode::KEY_F10,
        KeyCode::KEY_F11,
        KeyCode::KEY_F12,
        KeyCode::KEY_F13,
        KeyCode::KEY_F14,
        KeyCode::KEY_F15,
        KeyCode::KEY_F16,
        KeyCode::KEY_F17,
        KeyCode::KEY_F18,
        KeyCode::KEY_F19,
        KeyCode::KEY_F20,
    ];
    match usage {
        0x04..=0x1d => LETTERS.get(usize::from(usage - 0x04)).copied(),
        0x1e..=0x27 => DIGITS.get(usize::from(usage - 0x1e)).copied(),
        0x3a..=0x45 => FUNCTIONS.get(usize::from(usage - 0x3a)).copied(),
        0x68..=0x6f => FUNCTIONS.get(usize::from(usage - 0x68 + 12)).copied(),
        0x28 => Some(KeyCode::KEY_ENTER),
        0x29 => Some(KeyCode::KEY_ESC),
        0x2a => Some(KeyCode::KEY_BACKSPACE),
        0x2b => Some(KeyCode::KEY_TAB),
        0x2c => Some(KeyCode::KEY_SPACE),
        0x2d => Some(KeyCode::KEY_MINUS),
        0x2e => Some(KeyCode::KEY_EQUAL),
        0x2f => Some(KeyCode::KEY_LEFTBRACE),
        0x30 => Some(KeyCode::KEY_RIGHTBRACE),
        0x31 => Some(KeyCode::KEY_BACKSLASH),
        0x33 => Some(KeyCode::KEY_SEMICOLON),
        0x34 => Some(KeyCode::KEY_APOSTROPHE),
        0x35 => Some(KeyCode::KEY_GRAVE),
        0x36 => Some(KeyCode::KEY_COMMA),
        0x37 => Some(KeyCode::KEY_DOT),
        0x38 => Some(KeyCode::KEY_SLASH),
        0x46 => Some(KeyCode::KEY_SYSRQ),
        0x49 => Some(KeyCode::KEY_INSERT),
        0x4a => Some(KeyCode::KEY_HOME),
        0x4b => Some(KeyCode::KEY_PAGEUP),
        0x4c => Some(KeyCode::KEY_DELETE),
        0x4d => Some(KeyCode::KEY_END),
        0x4e => Some(KeyCode::KEY_PAGEDOWN),
        0x4f => Some(KeyCode::KEY_RIGHT),
        0x50 => Some(KeyCode::KEY_LEFT),
        0x51 => Some(KeyCode::KEY_DOWN),
        0x52 => Some(KeyCode::KEY_UP),
        _ => hid_keypad_usage_to_linux(usage),
    }
}

fn hid_keypad_usage_to_linux(usage: u8) -> Option<KeyCode> {
    const KEYPAD_DIGITS: [KeyCode; 10] = [
        KeyCode::KEY_KP1,
        KeyCode::KEY_KP2,
        KeyCode::KEY_KP3,
        KeyCode::KEY_KP4,
        KeyCode::KEY_KP5,
        KeyCode::KEY_KP6,
        KeyCode::KEY_KP7,
        KeyCode::KEY_KP8,
        KeyCode::KEY_KP9,
        KeyCode::KEY_KP0,
    ];
    match usage {
        0x54 => Some(KeyCode::KEY_KPSLASH),
        0x55 => Some(KeyCode::KEY_KPASTERISK),
        0x56 => Some(KeyCode::KEY_KPMINUS),
        0x57 => Some(KeyCode::KEY_KPPLUS),
        0x58 => Some(KeyCode::KEY_KPENTER),
        0x59..=0x62 => KEYPAD_DIGITS.get(usize::from(usage - 0x59)).copied(),
        0x63 => Some(KeyCode::KEY_KPDOT),
        0x67 => Some(KeyCode::KEY_KPEQUAL),
        _ => None,
    }
}

static SESSION_BUS: LazyLock<Option<DbusConn>> = LazyLock::new(|| {
    DbusConn::session()
        .map_err(|e| tracing::warn!("D-Bus session bus unavailable: {e}"))
        .ok()
});

static SYSTEM_BUS: LazyLock<Option<DbusConn>> = LazyLock::new(|| {
    DbusConn::system()
        .map_err(|e| tracing::warn!("D-Bus system bus unavailable: {e}"))
        .ok()
});

/// Skips the bus entirely when the session id is unset so we never lock every
/// session on the machine.
fn try_logind_lock() -> bool {
    let (Some(conn), Ok(id)) = (SYSTEM_BUS.as_ref(), std::env::var("XDG_SESSION_ID")) else {
        return false;
    };
    match conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "LockSession",
        &(id.as_str(),),
    ) {
        Ok(_) => {
            tracing::debug!("LockScreen via logind");
            true
        }
        Err(e) => {
            tracing::warn!("logind LockSession failed: {e}");
            false
        }
    }
}

/// Super+L covers non-systemd systems and the no-session-id case on GNOME/KDE.
fn lock_screen() {
    if try_logind_lock() {
        return;
    }
    tracing::debug!("LockScreen via Super+L key combo");
    let chord = generic_linux_lock_fallback_chord();
    press_key(chord.modifiers, chord.key);
}

/// Do not call logind `LockSession` here. A successful D-Bus reply only
/// signals the session; Hyprland does not listen, so treating OK as locked
/// skips the Omarchy helper and leaves the screen unlocked. Never Super+L —
/// that chord toggles workspace layout on Omarchy.
fn lock_screen_hyprland() {
    let helper = hyprland_lock_helper();
    run_helper_or_chord(helper, hyprland_lock_fallback_chord());
}

fn current_desktop() -> Option<String> {
    std::env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .map(|d| d.to_lowercase())
}

/// GNOME >= 42 already opens the interactive selector on a bare Print, and
/// that is what an unset or unrecognised desktop keeps. Cinnamon, MATE and
/// XFCE bind region capture to Shift+Print; KDE Plasma binds it to
/// Meta+Shift+Print.
fn capture_region_mods(desktop: Option<&str>) -> Vec<KeyCode> {
    let Some(desktop) = desktop else {
        return Vec::new();
    };
    let mut desktops = desktop.split(':');
    if desktops.clone().any(|d| d == "kde") {
        vec![KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTSHIFT]
    } else if desktops.any(|d| matches!(d, "x-cinnamon" | "cinnamon" | "mate" | "xfce")) {
        vec![KeyCode::KEY_LEFTSHIFT]
    } else {
        Vec::new()
    }
}

/// Ctrl+Alt is GNOME's stock binding, and what an unset or unrecognised
/// desktop keeps. COSMIC and KDE Plasma (KWin's "Switch One Desktop to the
/// Left/Right") bind Super+Ctrl+←/→ instead and leave Ctrl+Alt+←/→ unbound.
fn desktop_switch_mods(desktop: Option<&str>) -> &'static [KeyCode] {
    if desktop.is_some_and(|desktop| desktop.split(':').any(|d| matches!(d, "cosmic" | "kde"))) {
        &[KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTCTRL]
    } else {
        &[KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTALT]
    }
}

/// The `false` argument declines the "interactive" polkit prompt — if the
/// session isn't allowed to suspend, the call fails and is logged rather than
/// popping an authentication dialog from a background agent.
fn sleep_system() {
    let Some(conn) = SYSTEM_BUS.as_ref() else {
        tracing::warn!("no system bus — Sleep skipped");
        return;
    };
    match conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "Suspend",
        &(false,),
    ) {
        Ok(_) => tracing::debug!("Sleep via logind Suspend"),
        Err(e) => tracing::warn!("logind Suspend failed: {e}"),
    }
}

fn is_kde() -> bool {
    current_desktop().is_some_and(|d| d.contains("kde"))
}

fn kwin_bus() -> Option<&'static DbusConn> {
    SESSION_BUS.as_ref().or_else(|| {
        tracing::warn!("KDE session but no D-Bus session bus — KWin action skipped");
        None
    })
}

fn kwin_invoke_shortcut(effect: &str) {
    let Some(conn) = kwin_bus() else {
        return;
    };
    match conn.call_method(
        Some("org.kde.kglobalaccel"),
        "/component/kwin",
        Some("org.kde.kglobalaccel.Component"),
        "invokeShortcut",
        &(effect,),
    ) {
        Ok(_) => tracing::debug!(effect, "invoked KWin shortcut"),
        Err(e) => tracing::warn!("KWin invokeShortcut({effect}) failed: {e}"),
    }
}

/// Held across the read-then-write in [`kwin_toggle_show_desktop`]: a button
/// press and an Actions Ring selection run on different threads, and two
/// interleaved toggles would otherwise both read the same state and collapse
/// into one.
static SHOW_DESKTOP_TOGGLE: Mutex<()> = Mutex::new(());

/// Reads the current value first so the action mirrors the native toggle.
fn kwin_toggle_show_desktop() {
    let Some(conn) = kwin_bus() else {
        return;
    };
    let _toggle = SHOW_DESKTOP_TOGGLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let showing = match conn.call_method(
        Some("org.kde.KWin"),
        "/KWin",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.kde.KWin", "showingDesktop"),
    ) {
        Ok(reply) => match reply.body().deserialize::<zbus::zvariant::Value<'_>>() {
            Ok(value) => match value.downcast::<bool>() {
                Ok(showing) => showing,
                Err(e) => {
                    tracing::warn!("KWin showingDesktop decode failed: {e}");
                    return;
                }
            },
            Err(e) => {
                tracing::warn!("KWin showingDesktop decode failed: {e}");
                return;
            }
        },
        Err(e) => {
            tracing::warn!("KWin showingDesktop query failed: {e}");
            return;
        }
    };
    match conn.call_method(
        Some("org.kde.KWin"),
        "/KWin",
        Some("org.kde.KWin"),
        "showDesktop",
        &(!showing,),
    ) {
        Ok(_) => tracing::debug!(showing = !showing, "toggled KWin show-desktop"),
        Err(e) => tracing::warn!("KWin showDesktop failed: {e}"),
    }
}

/// `None` when the action was not handled — off KDE, or when the D-Bus call
/// failed — so the caller can fall back to a key combo.
fn kwin_switch_desktop(method: &str) -> Option<()> {
    if !is_kde() {
        return None;
    }
    let conn = kwin_bus()?;
    match conn.call_method(
        Some("org.kde.KWin"),
        "/KWin",
        Some("org.kde.KWin"),
        method,
        &(),
    ) {
        Ok(_) => {
            tracing::debug!(method, "switched virtual desktop via KWin");
            Some(())
        }
        Err(e) => {
            tracing::warn!("KWin {method} failed: {e}");
            None
        }
    }
}

/// A player that has not answered by then counts as unknown, so one hung idle
/// app cannot hold the command up.
const MPRIS_STATUS_DEADLINE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::AsRefStr)]
enum MprisCommand {
    PlayPause,
    Next,
    Previous,
}

impl MprisCommand {
    fn fallback(self) -> KeyCode {
        match self {
            Self::PlayPause => KeyCode::KEY_PLAYPAUSE,
            Self::Next => KeyCode::KEY_NEXTSONG,
            Self::Previous => KeyCode::KEY_PREVIOUSSONG,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, strum::EnumString)]
enum PlaybackStatus {
    Playing,
    Paused,
    Stopped,
}

/// Falls back to the corresponding XF86 multimedia key when no player is
/// clearly the one in use, so the desktop's media-key daemon picks it. When a
/// player is chosen but the call fails, the fallback is suppressed to avoid
/// double-toggling (the player likely handles the XF86 key too).
///
/// The bus calls run on their own thread, in press order, so a slow player
/// never holds up the button worker that dispatched the action.
fn mpris_command(command: MprisCommand) {
    if !MEDIA_QUEUE
        .as_ref()
        .is_some_and(|queue| queue.push(command))
    {
        run_mpris_command(command);
    }
}

static MEDIA_QUEUE: LazyLock<Option<MediaQueue>> =
    LazyLock::new(|| MediaQueue::spawn(run_mpris_command));

/// For short-lived callers such as the `inject_action` example that would
/// otherwise exit before the command reaches the player.
pub(super) fn flush_media(timeout: Duration) {
    if let Some(queue) = MEDIA_QUEUE.as_ref()
        && !queue.flush(timeout)
    {
        tracing::warn!("media commands still running after {timeout:?}");
    }
}

enum MediaJob {
    Command(MprisCommand),
    Flush(mpsc::SyncSender<()>),
}

struct MediaQueue(Mutex<mpsc::Sender<MediaJob>>);

impl MediaQueue {
    fn spawn(run: impl Fn(MprisCommand) + Send + 'static) -> Option<Self> {
        let (tx, rx) = mpsc::channel::<MediaJob>();
        std::thread::Builder::new()
            .name("openlogi-mpris".into())
            .spawn(move || {
                for job in rx {
                    match job {
                        MediaJob::Command(command) => run(command),
                        MediaJob::Flush(done) => drop(done.send(())),
                    }
                }
            })
            .map_err(|e| tracing::warn!("MPRIS worker failed to start: {e}"))
            .ok()?;
        Some(Self(Mutex::new(tx)))
    }

    fn send(&self, job: MediaJob) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send(job)
            .is_ok()
    }

    fn push(&self, command: MprisCommand) -> bool {
        self.send(MediaJob::Command(command))
    }

    fn flush(&self, timeout: Duration) -> bool {
        let (done, finished) = mpsc::sync_channel(1);
        self.send(MediaJob::Flush(done)) && finished.recv_timeout(timeout).is_ok()
    }
}

fn run_mpris_command(command: MprisCommand) {
    let sent = SESSION_BUS.as_ref().and_then(|conn| {
        try_mpris_command(&SessionMpris(conn.clone()), command, MPRIS_STATUS_DEADLINE)
    });
    if sent.is_none() {
        press_key(&[], command.fallback());
    }
}

/// A seam so tests can stand in for the bus.
trait MprisBus: Clone + Send + 'static {
    /// `None` when the bus does not answer.
    fn names(&self) -> Option<Vec<String>>;
    /// `Playing`, `Paused` or `Stopped`, or `None` when the player does not answer.
    fn playback_status(&self, player: &str) -> Option<PlaybackStatus>;
    fn send(&self, player: &str, command: MprisCommand) -> Result<(), String>;
}

#[derive(Clone)]
struct SessionMpris(DbusConn);

impl MprisBus for SessionMpris {
    fn names(&self) -> Option<Vec<String>> {
        let reply = self
            .0
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "ListNames",
                &(),
            )
            .ok()?;
        reply.body().deserialize::<Vec<String>>().ok()
    }

    fn playback_status(&self, player: &str) -> Option<PlaybackStatus> {
        let reply = self
            .0
            .call_method(
                Some(player),
                "/org/mpris/MediaPlayer2",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.mpris.MediaPlayer2.Player", "PlaybackStatus"),
            )
            .ok()?;
        let body = reply.body();
        let value = body.deserialize::<zbus::zvariant::Value<'_>>().ok()?;
        value.downcast::<String>().ok()?.parse().ok()
    }

    fn send(&self, player: &str, command: MprisCommand) -> Result<(), String> {
        self.0
            .call_method(
                Some(player),
                "/org/mpris/MediaPlayer2",
                Some("org.mpris.MediaPlayer2.Player"),
                command.as_ref(),
                &(),
            )
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// `None` means no player was chosen and the caller should press the XF86 key
/// instead.
fn try_mpris_command(bus: &impl MprisBus, command: MprisCommand, deadline: Duration) -> Option<()> {
    let names: Vec<String> = bus
        .names()?
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
        .collect();
    let players = playback_statuses(bus, names, deadline);
    let Some(player) = pick_player(&players) else {
        tracing::debug!(
            players = players.len(),
            "no MPRIS player clearly in use — {command:?} via XF86 key fallback"
        );
        return None;
    };
    match bus.send(player, command) {
        Ok(()) => tracing::debug!("MPRIS {command:?} via {player}"),
        Err(e) => tracing::warn!("MPRIS {command:?} on {player} failed: {e}"),
    }
    Some(())
}

/// A late answer is dropped by its own thread.
fn playback_statuses<B: MprisBus>(
    bus: &B,
    names: Vec<String>,
    deadline: Duration,
) -> Vec<(String, Option<PlaybackStatus>)> {
    let (tx, rx) = mpsc::channel();
    for (index, name) in names.iter().enumerate() {
        let (bus, name, tx) = (bus.clone(), name.clone(), tx.clone());
        let spawned = std::thread::Builder::new()
            .name("openlogi-mpris-status".into())
            .spawn(move || {
                let _ = tx.send((index, bus.playback_status(&name)));
            });
        if let Err(e) = spawned {
            tracing::debug!("MPRIS status query not started: {e}");
        }
    }
    drop(tx);
    let mut statuses = vec![None; names.len()];
    let until = Instant::now() + deadline;
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok((index, status)) => statuses[index] = status,
            // Timeout, or every query has answered.
            Err(_) => break,
        }
    }
    names.into_iter().zip(statuses).collect()
}

/// `ListNames` order is arbitrary, so with several paused or stopped players
/// there is no telling which one is in use: `None` hands the key to the
/// desktop, which tracks the last-used player.
fn pick_player(players: &[(String, Option<PlaybackStatus>)]) -> Option<&str> {
    let named = |status| {
        players
            .iter()
            .filter(|(_, s)| *s == Some(status))
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
    };
    if let Some(playing) = named(PlaybackStatus::Playing).first() {
        return Some(playing);
    }
    if let [only] = named(PlaybackStatus::Paused)[..] {
        return Some(only);
    }
    match players {
        [(only, _)] => Some(only.as_str()),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Launch {
    Opener,
    /// `xdg-open` cannot be trusted with these: KDE opens a `.desktop` file as text
    /// (#2525).
    Entry(PathBuf),
    Program(PathBuf),
}

/// `is_executable`, `on_path` and `find_entry` are injected so the decision
/// table is testable without touching the real filesystem or `PATH`.
fn classify(
    target: &str,
    is_executable: &dyn Fn(&Path) -> bool,
    on_path: &dyn Fn(&str) -> Option<PathBuf>,
    find_entry: &dyn Fn(&str) -> Option<PathBuf>,
) -> Launch {
    if target.contains("://") {
        return Launch::Opener;
    }
    // A desktop entry is activated, not spawned: activation reads Exec= and
    // applies the entry's Terminal / StartupNotify keys.
    if Path::new(target)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"))
    {
        return Launch::Entry(PathBuf::from(target));
    }
    if target.contains('/') {
        let path = Path::new(target);
        return if is_executable(path) {
            Launch::Program(path.to_path_buf())
        } else {
            Launch::Opener
        };
    }
    // The GUI's free-text field invites an application's name ("Dolphin" for
    // `dolphin`).
    on_path(target)
        .map(Launch::Program)
        .or_else(|| find_entry(target).map(Launch::Entry))
        .unwrap_or(Launch::Opener)
}

/// Most preferred first.
fn application_dirs() -> Vec<PathBuf> {
    openlogi_core::paths::xdg_data_dirs()
        .into_iter()
        .map(|dir| dir.join("applications"))
        .collect()
}

fn find_entry_in(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter().find_map(|dir| {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
            .collect();
        // read_dir order is arbitrary; sort so the same name always picks
        // the same entry.
        entries.sort();
        entries.into_iter().find(|path| entry_matches(path, name))
    })
}

/// A reverse-DNS file name (`org.kde.dolphin.desktop`) also matches by its last
/// part.
fn entry_matches(path: &Path, name: &str) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let last = stem.rsplit('.').next().unwrap_or(stem);
    if stem.eq_ignore_ascii_case(name) || last.eq_ignore_ascii_case(name) {
        return true;
    }
    std::fs::read_to_string(path).is_ok_and(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("Name="))
            .is_some_and(|entry_name| entry_name.trim().eq_ignore_ascii_case(name.trim()))
    })
}

fn find_entry(name: &str) -> Option<PathBuf> {
    find_entry_in(&application_dirs(), name)
}

/// KDE's `kioclient` is `kioclient5` on Plasma 5. `false` when no launcher is
/// installed, so the caller falls back to the opener.
fn launch_entry(entry: &Path) -> bool {
    launch_entry_with(entry, on_path)
}

/// The launcher lookup is injected so tests can point it at stand-in launchers.
fn launch_entry_with(entry: &Path, find: impl Fn(&str) -> Option<PathBuf>) -> bool {
    const LAUNCHERS: &[(&str, &str)] = &[
        ("gio", "launch"),
        ("kioclient", "exec"),
        ("kioclient5", "exec"),
    ];
    for (launcher, verb) in LAUNCHERS {
        let Some(program) = find(launcher) else {
            continue;
        };
        let mut launch = super::detach::user_program(&program);
        launch.arg(verb).arg(entry);
        match super::detach::launch(launch, "desktop-entry launcher") {
            Ok(()) => return true,
            Err(error) => tracing::warn!(
                %error,
                launcher = %program.display(),
                entry = %entry.display(),
                "could not start the desktop-entry launcher"
            ),
        }
    }
    false
}

/// A mode check, not an effective-permission one: a file executable only by
/// another user still answers `true` here. That is deliberate — this decides
/// *classification*, and the exec itself is the authority on whether the
/// program can actually run.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn path_matches(name: &str) -> Vec<PathBuf> {
    std::env::var_os("PATH").map_or_else(Vec::new, |paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .filter(|candidate| is_executable(candidate))
            .collect()
    })
}

fn on_path(name: &str) -> Option<PathBuf> {
    path_matches(name).into_iter().next()
}

#[derive(Debug, PartialEq, Eq)]
enum Spawn {
    Started(PathBuf),
    /// Every candidate was refused for permissions.
    PermissionDenied,
    /// No candidate started and at least one was refused for a reason other
    /// than permissions.
    NotRunnable,
}

/// The mode check behind [`is_executable`] cannot tell a file executable only
/// by another user, or a script whose interpreter is missing, from one this
/// user can run, so an earlier `PATH` match must not shadow a runnable later
/// one.
fn spawn_first(candidates: impl IntoIterator<Item = PathBuf>) -> Spawn {
    let mut outcome = Spawn::PermissionDenied;
    for program in candidates {
        match super::detach::launch(super::detach::user_program(&program), "application") {
            Ok(()) => return Spawn::Started(program),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                tracing::warn!(
                    %error,
                    program = %program.display(),
                    "the configured application is not executable by this user"
                );
            }
            // Any other refusal means the mode bit was misleading — a data
            // file with the bit set, a script with no interpreter, a path
            // that vanished. If no later candidate starts, those are the
            // desktop opener's business after all.
            Err(error) => {
                tracing::warn!(
                    %error,
                    program = %program.display(),
                    "not a runnable program"
                );
                outcome = Spawn::NotRunnable;
            }
        }
    }
    outcome
}

/// `xdg-open` — what `opener` calls on Linux — *opens* a file: handed
/// `/usr/bin/nautilus` it looks for something claiming
/// `application/x-executable` and, finding nothing, does nothing at all (#775).
/// A path to an executable, or a bare command name on `PATH`, has to be spawned
/// instead. A `.desktop` file, or an application name such as `Dolphin` that
/// matches one, is activated through a desktop-entry launcher: KDE's `xdg-open`
/// opens the file as text and sends a bare name to the browser (#2525).
///
/// The spawn runs on the calling thread so its result decides the return
/// value; [`super::detach::launch`] moves the program out of the agent's
/// reach and reaps it in the background.
///
/// `Command::spawn` reports a failed `exec` — the target is not a valid binary,
/// or vanished between the check and the call — rather than succeeding and
/// failing later, so a spawn refused for anything but permissions is reported
/// as unhandled here and the caller falls through to the opener.
pub(super) fn launch_program(target: &str) -> bool {
    let program = match classify(target, &is_executable, &on_path, &find_entry) {
        Launch::Opener => return false,
        Launch::Entry(entry) => return launch_entry(&entry),
        Launch::Program(program) => program,
    };
    let candidates = if target.contains('/') {
        vec![program]
    } else {
        path_matches(target)
    };
    // Not executable *by this user*: the opener cannot run it either, and
    // handing a binary to `xdg-open` risks it landing in a text editor.
    // Report it handled so nothing else is tried.
    !matches!(spawn_first(candidates), Spawn::NotRunnable)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;
    use std::process::Command;

    use evdev::{KeyCode, RelativeAxisCode};
    use openlogi_core::binding::{
        HeldKeys, KeyCombo, KeyboardUsage, MouseButton, NativeAction, ScrollDirection, Shortcut,
    };

    use std::path::PathBuf;
    use std::process::Stdio;

    use std::os::unix::fs::PermissionsExt as _;

    use super::{
        HELPER_PREFIXES, InjectorLayout, KEY_CAPABILITIES, Launch, LayoutKey, LayoutLookup,
        LayoutUnknown, MediaQueue, MprisBus, MprisCommand, PhysicalChord, PlaybackStatus,
        RUNS_AS_USER_SERVICE, ScrollOutput, Spawn, action_scroll, capture_region_mods, classify,
        combo, desktop_switch_mods, find_entry_in, generic_linux_lock_fallback_chord, held_chord,
        held_key, hid_usage_to_linux, hyprland_helper, hyprland_lock_fallback_chord,
        hyprland_lock_helper, hyprland_session_from_signature, is_executable, key_ev,
        key_phase_events, keycode, launch_entry_with, launch_program, mouse_edge_events, on_path,
        pick_player, rel_ev, resolve_allowlisted_under, runs_as_user_service, scroll_events,
        spawn_first, syn, try_mpris_command, unheld_press, wait_with_retry,
    };
    use crate::inject::tests::NoLayout;
    use crate::inject::{HeldKey, HeldOutput, HoldTransition, KeyPhase};

    /// A held button is one edge per frame, so the release can come later. The
    /// kernel drops a code the device never registered, so check that too.
    #[test]
    fn a_mouse_edge_is_one_registered_button_event_in_its_own_frame() {
        for (button, code) in [
            (MouseButton::Left, KeyCode::BTN_LEFT),
            (MouseButton::Right, KeyCode::BTN_RIGHT),
            (MouseButton::Middle, KeyCode::BTN_MIDDLE),
            (MouseButton::Back, KeyCode::BTN_SIDE),
            (MouseButton::Forward, KeyCode::BTN_EXTRA),
            (MouseButton::Button6, KeyCode::BTN_FORWARD),
            (MouseButton::Button7, KeyCode::BTN_BACK),
            (MouseButton::Button8, KeyCode::BTN_TASK),
            (MouseButton::Button9, KeyCode::new(0x118)),
        ] {
            assert!(KEY_CAPABILITIES.contains(&code), "{code:?} not registered");
            for (phase, value) in [(KeyPhase::Down, 1), (KeyPhase::Up, 0)] {
                let events: Vec<_> = mouse_edge_events(button, phase)
                    .iter()
                    .map(|event| (event.event_type(), event.code(), event.value()))
                    .collect();
                let expected = [key_ev(code, value), syn()]
                    .map(|event| (event.event_type(), event.code(), event.value()));
                assert_eq!(events, expected, "{button:?} {phase:?}");
            }
        }
    }

    fn players(list: &[(&str, Option<&str>)]) -> Vec<(String, Option<PlaybackStatus>)> {
        list.iter()
            .map(|(n, s)| {
                (
                    format!("org.mpris.MediaPlayer2.{n}"),
                    s.and_then(|s| s.parse().ok()),
                )
            })
            .collect()
    }

    /// Name, `PlaybackStatus` (`None` fails the property read) and how long the
    /// status query takes, per player.
    #[derive(Clone)]
    struct FakeBus {
        players: std::sync::Arc<Vec<(&'static str, Option<&'static str>, std::time::Duration)>>,
        sent: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl FakeBus {
        fn new(players: &[(&'static str, Option<&'static str>, u64)]) -> Self {
            Self {
                players: std::sync::Arc::new(
                    players
                        .iter()
                        .map(|&(n, s, ms)| (n, s, std::time::Duration::from_millis(ms)))
                        .collect(),
                ),
                sent: std::sync::Arc::default(),
            }
        }

        fn sent(&self) -> Vec<(String, String)> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl MprisBus for FakeBus {
        fn names(&self) -> Option<Vec<String>> {
            let mut names = vec!["org.freedesktop.Notifications".to_owned()];
            names.extend(
                self.players
                    .iter()
                    .map(|(n, ..)| format!("org.mpris.MediaPlayer2.{n}")),
            );
            Some(names)
        }

        fn playback_status(&self, player: &str) -> Option<PlaybackStatus> {
            let (_, status, delay) = self.players.iter().find(|(n, ..)| player.ends_with(n))?;
            std::thread::sleep(*delay);
            status.and_then(|s| s.parse().ok())
        }

        fn send(&self, player: &str, command: MprisCommand) -> Result<(), String> {
            self.sent
                .lock()
                .unwrap()
                .push((player.to_owned(), command.as_ref().to_owned()));
            Ok(())
        }
    }

    #[test]
    fn the_command_reaches_the_playing_player_through_the_bus() {
        let bus = FakeBus::new(&[
            ("chromium.instance1", Some("Stopped"), 0),
            ("firefox.instance_1_2", Some("Playing"), 0),
            ("spotify", None, 0),
        ]);
        let deadline = std::time::Duration::from_secs(5);
        assert_eq!(
            try_mpris_command(&bus, MprisCommand::PlayPause, deadline),
            Some(())
        );
        assert_eq!(
            bus.sent(),
            [(
                "org.mpris.MediaPlayer2.firefox.instance_1_2".to_owned(),
                "PlayPause".to_owned()
            )]
        );

        let unclear = FakeBus::new(&[("chromium.instance1", None, 0), ("spotify", None, 0)]);
        assert_eq!(
            try_mpris_command(&unclear, MprisCommand::Next, deadline),
            None
        );
        assert!(unclear.sent().is_empty());
    }

    #[test]
    fn a_flush_waits_for_the_media_commands_queued_before_it() {
        // A short-lived caller (inject_action) must not exit before a slow
        // command has reached the player.
        let ran = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = std::sync::Arc::clone(&ran);
        let queue = MediaQueue::spawn(move |command| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            log.lock().unwrap().push(command);
        })
        .expect("worker starts");
        assert!(queue.push(MprisCommand::PlayPause));
        assert!(queue.push(MprisCommand::Next));
        assert!(queue.flush(std::time::Duration::from_secs(5)));
        assert_eq!(
            *ran.lock().unwrap(),
            [MprisCommand::PlayPause, MprisCommand::Next]
        );

        assert!(queue.push(MprisCommand::Previous));
        assert!(!queue.flush(std::time::Duration::from_millis(10)));
    }

    #[test]
    fn a_slow_idle_player_does_not_delay_the_command() {
        // A hung idle app must not hold the press for its D-Bus timeout.
        let bus = FakeBus::new(&[
            ("chromium.instance1", Some("Stopped"), 3_000),
            ("spotify", Some("Playing"), 0),
        ]);
        let started = std::time::Instant::now();
        assert_eq!(
            try_mpris_command(
                &bus,
                MprisCommand::PlayPause,
                std::time::Duration::from_millis(200)
            ),
            Some(())
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            bus.sent(),
            [(
                "org.mpris.MediaPlayer2.spotify".to_owned(),
                "PlayPause".to_owned()
            )]
        );
    }

    #[test]
    fn a_media_key_goes_to_the_player_in_use_not_the_first_name_on_the_bus() {
        // #2636: an idle Electron app listed first must not swallow the key.
        let bus = players(&[
            ("chromium.instance1", Some("Stopped")),
            ("firefox.instance_1_2", Some("Playing")),
            ("spotify", Some("Paused")),
        ]);
        assert_eq!(
            pick_player(&bus),
            Some("org.mpris.MediaPlayer2.firefox.instance_1_2")
        );

        let one_paused = players(&[
            ("chromium.instance1", Some("Stopped")),
            ("spotify", Some("Paused")),
        ]);
        assert_eq!(
            pick_player(&one_paused),
            Some("org.mpris.MediaPlayer2.spotify")
        );

        // Several paused players: the bus cannot tell which was last used, the desktop can.
        let two_paused = players(&[
            ("chromium.instance1", Some("Stopped")),
            ("firefox.instance_1_2", Some("Paused")),
            ("spotify", Some("Paused")),
        ]);
        assert_eq!(pick_player(&two_paused), None);

        let alone = players(&[("spotify", None)]);
        assert_eq!(pick_player(&alone), Some("org.mpris.MediaPlayer2.spotify"));
        assert_eq!(pick_player(&[]), None);
    }

    #[test]
    fn held_chord_edges_use_inverse_key_order() {
        let modifiers = [KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTSHIFT];
        assert_eq!(
            key_phase_events(&modifiers, KeyCode::KEY_P, KeyPhase::Down),
            vec![
                key_ev(KeyCode::KEY_LEFTCTRL, 1),
                key_ev(KeyCode::KEY_LEFTSHIFT, 1),
                key_ev(KeyCode::KEY_P, 1),
                syn(),
            ]
        );
        assert_eq!(
            key_phase_events(&modifiers, KeyCode::KEY_P, KeyPhase::Up),
            vec![
                key_ev(KeyCode::KEY_P, 0),
                key_ev(KeyCode::KEY_LEFTSHIFT, 0),
                key_ev(KeyCode::KEY_LEFTCTRL, 0),
                syn(),
            ]
        );
    }

    /// The one-shot chord's release would lift the held chord's modifier while that
    /// chord is still held (#2413). Cmd shares Control's key, so a held Cmd chord
    /// keeps the tapped chord's Ctrl out too.
    #[test]
    fn one_shot_chord_leaves_held_chord_modifiers_alone() {
        let mods = [KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTSHIFT];
        assert_eq!(
            unheld_press(&mods, KeyCode::KEY_C, &HeldOutput::default()),
            Some(mods.to_vec())
        );

        let mut output = HeldOutput::default();
        let chord: KeyCombo = "Cmd+X".parse().expect("test chord must be valid");
        let chord = held_chord(&chord, HeldKeys::ModifiersOnly, &NoLayout);
        let _ = output.transition(None, Some(&chord));
        assert_eq!(
            unheld_press(&mods, KeyCode::KEY_C, &output),
            Some(vec![KeyCode::KEY_LEFTSHIFT]),
            "the held chord's Ctrl must get neither edge"
        );

        let _ = output.transition(Some(&chord), None);
        assert_eq!(
            unheld_press(&mods, KeyCode::KEY_C, &output),
            Some(mods.to_vec()),
            "a released chord no longer keeps its Ctrl out"
        );
    }

    /// A session whose layout changes after every look, starting with US.
    #[derive(Default)]
    struct SwitchingLayout(Cell<usize>);

    impl LayoutLookup for SwitchingLayout {
        fn layout_key(&self, ch: char) -> Result<Option<LayoutKey>, LayoutUnknown> {
            let looks = self.0.replace(self.0.get() + 1);
            if looks % 2 == 0 {
                NoLayout.layout_key(ch)
            } else {
                German.layout_key(ch)
            }
        }
    }

    struct German;

    impl LayoutLookup for German {
        fn layout_key(&self, ch: char) -> Result<Option<LayoutKey>, LayoutUnknown> {
            let (code, modifiers) = match ch {
                'z' => (KeyCode::KEY_Y, vec![]),
                '7' => (KeyCode::KEY_7, vec![]),
                '/' => (KeyCode::KEY_7, vec![KeyCode::KEY_LEFTSHIFT]),
                '[' => (KeyCode::KEY_8, vec![KeyCode::KEY_RIGHTALT]),
                _ => return Ok(None),
            };
            Ok(Some(LayoutKey { code, modifiers }))
        }
    }

    fn own_modifiers(combo: &KeyCombo) -> Vec<KeyCode> {
        PhysicalChord::resolve(combo, &NoLayout)
            .expect("no layout to wait for")
            .modifiers
    }

    fn test_combo(label: &str) -> KeyCombo {
        label.parse().expect("test chord must be valid")
    }

    fn physical(modifiers: &[KeyCode], key: KeyCode) -> PhysicalChord {
        PhysicalChord {
            modifiers: modifiers.to_vec(),
            key: Some(key),
        }
    }

    #[test]
    fn a_chord_gets_the_modifiers_its_layout_needs() {
        const CTRL: KeyCode = KeyCode::KEY_LEFTCTRL;
        const SHIFT: KeyCode = KeyCode::KEY_LEFTSHIFT;
        for (label, modifiers, key) in [
            ("Ctrl+Z", &[CTRL][..], KeyCode::KEY_Y),
            ("Ctrl+/", &[CTRL, SHIFT], KeyCode::KEY_7),
            ("Ctrl+Shift+/", &[CTRL, SHIFT], KeyCode::KEY_7),
            ("Ctrl+[", &[CTRL, KeyCode::KEY_RIGHTALT], KeyCode::KEY_8),
            ("Ctrl+Left", &[CTRL], KeyCode::KEY_LEFT),
        ] {
            assert_eq!(
                PhysicalChord::resolve(&test_combo(label), &German),
                Some(physical(modifiers, key)),
                "{label}"
            );
        }
    }

    #[test]
    fn a_chord_without_a_layout_keeps_its_us_position() {
        assert_eq!(
            PhysicalChord::resolve(&test_combo("Ctrl+/"), &NoLayout),
            Some(physical(&[KeyCode::KEY_LEFTCTRL], KeyCode::KEY_SLASH))
        );
    }

    /// A desktop that has not answered yet.
    struct Stalled;

    impl LayoutLookup for Stalled {
        fn layout_key(&self, _: char) -> Result<Option<LayoutKey>, LayoutUnknown> {
            Err(LayoutUnknown)
        }
    }

    /// At its US position Undo would close the document on AZERTY (#2524).
    #[test]
    fn a_chord_is_not_sent_while_the_layout_is_unknown() {
        let undo = test_combo("Ctrl+Z");
        assert_eq!(PhysicalChord::resolve(&undo, &Stalled), None);
        for keys in [HeldKeys::WholeChord, HeldKeys::ModifiersOnly] {
            let chord = held_chord(&undo, keys, &Stalled);
            let pressed = HeldOutput::default().transition(None, Some(&chord));
            assert_eq!(pressed, HoldTransition::default());
        }
        assert_eq!(
            PhysicalChord::resolve(&test_combo("Ctrl+Left"), &Stalled),
            Some(physical(&[KeyCode::KEY_LEFTCTRL], KeyCode::KEY_LEFT)),
            "no layout moves an arrow key"
        );
    }

    /// X has the French map on its core keyboard and the US one on keyboards
    /// added later. Read before the injector exists, Undo was `KEY_W`, which the
    /// new injector then sent as Ctrl+W.
    #[test]
    fn first_chord_uses_injector_keymap() {
        thread_local! {
            static INJECTOR_EXISTS: Cell<bool> = const { Cell::new(false) };
        }
        struct PerDeviceKeymaps;
        impl LayoutLookup for PerDeviceKeymaps {
            fn layout_key(&self, _: char) -> Result<Option<LayoutKey>, LayoutUnknown> {
                let code = if INJECTOR_EXISTS.get() {
                    KeyCode::KEY_Z
                } else {
                    KeyCode::KEY_W
                };
                Ok(Some(LayoutKey {
                    code,
                    modifiers: Vec::new(),
                }))
            }
        }
        let layout = InjectorLayout {
            create_injector: || INJECTOR_EXISTS.set(true),
            session: PerDeviceKeymaps,
        };
        assert_eq!(
            PhysicalChord::resolve(&test_combo("Ctrl+Z"), &layout),
            Some(physical(&[KeyCode::KEY_LEFTCTRL], KeyCode::KEY_Z))
        );
    }

    /// Two looks would press the US key of `/` with the Shift German needs.
    #[test]
    fn chord_uses_one_layout_snapshot() {
        let layout = SwitchingLayout::default();
        let slash = test_combo("Ctrl+/");
        assert_eq!(
            PhysicalChord::resolve(&slash, &layout),
            Some(physical(&[KeyCode::KEY_LEFTCTRL], KeyCode::KEY_SLASH))
        );
        assert_eq!(
            PhysicalChord::resolve(&slash, &layout),
            Some(physical(
                &[KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTSHIFT],
                KeyCode::KEY_7
            ))
        );
    }

    /// The layout changes between the two edges of the hold.
    #[test]
    fn a_held_chord_releases_the_keys_it_pressed() {
        let layout = SwitchingLayout::default();
        let chord = held_chord(&test_combo("Ctrl+Z"), HeldKeys::WholeChord, &layout);
        let mut held = HeldOutput::default();
        let pressed = held.transition(None, Some(&chord));
        assert_eq!(
            pressed.down,
            [HeldKey::Control, HeldKey::Key(KeyCode::KEY_Z)]
        );
        let released = held.transition(Some(&chord), None);
        assert_eq!(released.up, pressed.down);
    }

    /// QWERTZ has `7` and `/` on one key. Only the last hold to end lifts it.
    #[test]
    fn overlapping_holds_share_resolved_key() {
        let seven = held_chord(&test_combo("Ctrl+7"), HeldKeys::WholeChord, &German);
        let slash = held_chord(&test_combo("Ctrl+/"), HeldKeys::WholeChord, &German);
        for (first, last) in [(&seven, &slash), (&slash, &seven)] {
            let mut held = HeldOutput::default();
            let _ = held.transition(None, Some(&seven));
            assert_eq!(
                held.transition(None, Some(&slash)).down,
                [HeldKey::Shift],
                "Ctrl and the key are down already"
            );
            let key = HeldKey::Key(KeyCode::KEY_7);
            assert!(!held.transition(Some(first), None).up.contains(&key));
            assert!(held.transition(Some(last), None).up.contains(&key));
        }
    }

    #[test]
    fn a_press_leaves_the_keys_of_a_held_chord_alone() {
        let mut held = HeldOutput::default();
        let chord = held_chord(&test_combo("Ctrl+["), HeldKeys::WholeChord, &German);
        let _ = held.transition(None, Some(&chord));
        assert_eq!(
            unheld_press(
                &[KeyCode::KEY_RIGHTALT, KeyCode::KEY_LEFTSHIFT],
                KeyCode::KEY_9,
                &held
            ),
            Some(vec![KeyCode::KEY_LEFTSHIFT])
        );
        assert_eq!(unheld_press(&[], KeyCode::KEY_8, &held), None);
    }

    /// A layout whose `AltGr` is a key a chord can name shares that key's owner.
    #[test]
    fn a_key_has_one_owner() {
        for key in KEY_CAPABILITIES {
            assert_eq!(keycode(held_key(*key)), *key);
        }
        assert_eq!(held_key(KeyCode::KEY_LEFTMETA), HeldKey::Super);
    }

    /// #775: configuring `/usr/bin/nautilus` (or bare `nautilus`) did
    /// nothing, because `xdg-open` opens files rather than running them.
    #[test]
    fn executables_are_run_and_everything_else_goes_to_the_opener() {
        let executable = |p: &Path| p == Path::new("/usr/bin/nautilus");
        let on_path = |name: &str| (name == "nautilus").then(|| PathBuf::from("/usr/bin/nautilus"));
        let no_entry = |_: &str| None;

        assert_eq!(
            classify("/usr/bin/nautilus", &executable, &on_path, &no_entry),
            Launch::Program(PathBuf::from("/usr/bin/nautilus")),
            "an executable path is a program to run"
        );
        assert_eq!(
            classify("nautilus", &executable, &on_path, &no_entry),
            Launch::Program(PathBuf::from("/usr/bin/nautilus")),
            "a bare command name resolves through PATH"
        );

        for opener in [
            "https://example.com",
            "/home/u/Documents",
            "/home/u/notes.txt",
            "definitely-not-on-path",
        ] {
            assert_eq!(
                classify(opener, &executable, &on_path, &no_entry),
                Launch::Opener,
                "{opener} belongs to the desktop opener"
            );
        }
    }

    /// libinput reads only the hi-res axes of a device that has them, so a
    /// scroll action without them does nothing.
    #[test]
    fn scroll_actions_send_hi_res_and_legacy_axes_in_one_frame() {
        let (wheel, wheel_hi) = (
            RelativeAxisCode::REL_WHEEL,
            RelativeAxisCode::REL_WHEEL_HI_RES,
        );
        let (hwheel, hwheel_hi) = (
            RelativeAxisCode::REL_HWHEEL,
            RelativeAxisCode::REL_HWHEEL_HI_RES,
        );
        for (direction, hi_res, legacy, sign) in [
            (ScrollDirection::Up, wheel_hi, wheel, 1),
            (ScrollDirection::Down, wheel_hi, wheel, -1),
            (ScrollDirection::Right, hwheel_hi, hwheel, 1),
            (ScrollDirection::Left, hwheel_hi, hwheel, -1),
        ] {
            assert_eq!(
                scroll_events(&mut ScrollOutput::default(), action_scroll(direction)),
                vec![rel_ev(hi_res, sign * 360), rel_ev(legacy, sign * 3), syn()],
                "scroll {direction:?}"
            );
        }
    }

    /// A path that classifies as a program but cannot be exec'd must report itself
    /// unhandled, so the caller still hands it to the desktop opener (#839 review).
    #[test]
    fn a_refused_spawn_is_reported_as_unhandled() {
        let dir = TempDir::new("launch");
        let path = dir.0.join("not-a-binary");
        std::fs::write(&path, b"\x7fELF this is not a loadable binary").expect("write file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("set mode");

        let target = path.to_str().expect("utf-8 temp path");
        assert_eq!(
            classify(target, &is_executable, &on_path, &|_: &str| None),
            Launch::Program(path.clone()),
            "the mode check classifies it as a program"
        );
        assert!(
            !launch_program(target),
            "an exec the kernel refuses must fall through to the opener"
        );
    }

    /// The desktop opener cannot run such a file either, so falling through to it
    /// would only repeat the failure with a binary in a text editor as the best
    /// case.
    #[test]
    fn an_unexecutable_program_is_not_passed_to_the_opener() {
        let dir = TempDir::new("eacces");
        let path = dir.0.join("no-permission");
        std::fs::write(&path, b"#!/bin/sh\ntrue\n").expect("write file");
        // Executable for group and other, never for the owner running this.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o011)).expect("set mode");

        if !exec_denied(&path) {
            return;
        }

        let target = path.to_str().expect("utf-8 temp path");
        assert_eq!(
            classify(target, &is_executable, &on_path, &|_: &str| None),
            Launch::Program(path.clone()),
            "the mode check still sees an execute bit"
        );
        assert!(
            launch_program(target),
            "an exec refused for permissions must not fall through to the opener"
        );
    }

    #[test]
    fn a_permission_refusal_moves_on_to_the_next_candidate() {
        let dir = TempDir::new("shadow");
        let denied = dir.0.join("true");
        std::fs::write(&denied, b"#!/bin/sh\ntrue\n").expect("write file");
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o011))
            .expect("set mode");
        if !exec_denied(&denied) {
            return;
        }
        let runnable = on_path("true").expect("true is on PATH");

        assert_eq!(
            spawn_first([denied.clone(), runnable.clone()]),
            Spawn::Started(runnable)
        );
        assert_eq!(spawn_first([denied]), Spawn::PermissionDenied);
    }

    #[test]
    fn a_missing_interpreter_moves_on_to_the_next_candidate() {
        let dir = TempDir::new("interp");
        let broken = dir.0.join("true");
        std::fs::write(&broken, b"#!/nonexistent/openlogi-interpreter\n").expect("write file");
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755))
            .expect("set mode");
        let runnable = on_path("true").expect("true is on PATH");

        assert_eq!(
            spawn_first([broken.clone(), runnable.clone()]),
            Spawn::Started(runnable)
        );
        assert_eq!(spawn_first([broken]), Spawn::NotRunnable);
    }

    /// Root (or any process with `CAP_DAC_OVERRIDE`) can run a file with only group
    /// and other execute bits, so permission-denial tests skip there.
    fn exec_denied(path: &Path) -> bool {
        match std::process::Command::new(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let _ = child.wait();
                false
            }
            Err(error) => error.kind() == std::io::ErrorKind::PermissionDenied,
        }
    }

    /// Created exclusively so a pre-planted path or symlink fails the test instead
    /// of redirecting it.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            Self::new_in(&std::env::temp_dir(), tag)
        }

        fn new_in(parent: &Path, tag: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt as _;
            use std::sync::atomic::{AtomicU32, Ordering};

            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let dir = parent.join(format!(
                "openlogi-{tag}-{}-{}-{nanos}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// `sh` is on `PATH` and executable on every Linux host.
    #[test]
    fn the_real_probes_resolve_a_shell_on_path() {
        let resolved = on_path("sh").expect("sh is on PATH");
        assert!(
            is_executable(&resolved),
            "{} is executable",
            resolved.display()
        );
        assert_eq!(
            classify("sh", &is_executable, &on_path, &|_: &str| None),
            Launch::Program(resolved)
        );
        assert_eq!(
            classify("/", &is_executable, &on_path, &|_: &str| None),
            Launch::Opener
        );
    }

    /// A `.desktop` entry is executable often enough that the extension check
    /// has to come first: activating the entry reads its `Exec=` and honours
    /// `Terminal=` and `StartupNotify=`, which spawning the file itself would
    /// not.
    #[test]
    fn an_executable_desktop_entry_is_activated_not_spawned() {
        assert_eq!(
            classify(
                "/usr/share/applications/foo.desktop",
                &|_: &Path| true,
                &|_: &str| None,
                &|_: &str| None
            ),
            Launch::Entry(PathBuf::from("/usr/share/applications/foo.desktop"))
        );
    }

    /// #2525: the GUI saves what the user typed, often the application's display
    /// name.
    #[test]
    fn an_application_name_resolves_to_its_desktop_entry() {
        let entry = PathBuf::from("/usr/share/applications/org.kde.dolphin.desktop");
        let find_entry = |name: &str| (name == "Dolphin").then(|| entry.clone());
        assert_eq!(
            classify("Dolphin", &|_: &Path| false, &|_: &str| None, &find_entry),
            Launch::Entry(entry.clone())
        );
        assert_eq!(
            classify("Nothing", &|_: &Path| false, &|_: &str| None, &find_entry),
            Launch::Opener
        );
    }

    #[test]
    fn desktop_entries_match_by_file_name_or_name_key() {
        let user = TempDir::new("apps-user");
        let system = TempDir::new("apps-system");
        let write = |dir: &Path, file: &str, name: &str| {
            let path = dir.join(file);
            std::fs::write(
                &path,
                format!("[Desktop Entry]\nType=Application\nName={name}\nName[de]=Anders\n"),
            )
            .expect("write entry");
            path
        };
        let dolphin = write(&system.0, "org.kde.dolphin.desktop", "Dolphin");
        let editor = write(&system.0, "org.example.Writer.desktop", "Text Editor");
        let shadow = write(&user.0, "dolphin.desktop", "My Dolphin");
        let dirs = [user.0.clone(), system.0.clone()];
        let only_system = [system.0.clone()];

        assert_eq!(
            find_entry_in(&only_system, "dolphin"),
            Some(dolphin.clone())
        );
        assert_eq!(find_entry_in(&only_system, "Dolphin"), Some(dolphin));
        assert_eq!(find_entry_in(&only_system, "text editor"), Some(editor));
        assert_eq!(
            find_entry_in(&only_system, "Anders"),
            None,
            "translations are ignored"
        );
        assert_eq!(
            find_entry_in(&dirs, "Dolphin"),
            Some(shadow),
            "the user's entry wins"
        );
        assert_eq!(find_entry_in(&dirs, "konsole"), None);
    }

    #[test]
    fn a_desktop_entry_goes_to_the_first_installed_launcher() {
        const LAUNCHER: &str = r#"#!/bin/sh
printf '%s %s %s' "${0##*/}" "$1" "$2" > "${0%/*}/ran"
"#;
        for tag in ["launchers", "launchers with spaces"] {
            let bin = TempDir::new(tag);
            let log = bin.0.join("ran");
            for name in ["gio", "kioclient"] {
                let path = bin.0.join(name);
                // Open the script for writing in a child so other tests cannot inherit its fd.
                let status = Command::new("/bin/sh")
                    .args([
                        "-c",
                        r#"printf '%s' "$1" > "$2""#,
                        "write-launcher",
                        LAUNCHER,
                    ])
                    .arg(&path)
                    .status()
                    .expect("write launcher");
                assert!(status.success(), "writing the launcher failed: {status}");
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("make launcher executable");
            }
            let entry = Path::new("/usr/share/applications/org.kde.dolphin.desktop");
            let ran = || {
                for _ in 0..100 {
                    if let Ok(text) = std::fs::read_to_string(&log)
                        && !text.is_empty()
                    {
                        std::fs::remove_file(&log).ok();
                        return text;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                panic!("no launcher ran ({tag})");
            };

            let installed = |names: &'static [&'static str]| {
                let bin = bin.0.clone();
                move |name: &str| names.contains(&name).then(|| bin.join(name))
            };
            assert!(
                launch_entry_with(entry, installed(&["gio", "kioclient"])),
                "{tag}"
            );
            assert_eq!(ran(), format!("gio launch {}", entry.display()), "{tag}");
            assert!(launch_entry_with(entry, installed(&["kioclient"])), "{tag}");
            assert_eq!(
                ran(),
                format!("kioclient exec {}", entry.display()),
                "{tag}"
            );
            assert!(
                !launch_entry_with(entry, installed(&[])),
                "no launcher sends the entry to the opener ({tag})"
            );
        }
    }

    #[test]
    fn modifiers_map_to_linux_without_duplicate_control() {
        let combo = "Cmd+Ctrl+Shift+Alt+A"
            .parse::<KeyCombo>()
            .expect("a valid shortcut must parse");
        assert_eq!(
            own_modifiers(&combo),
            vec![
                KeyCode::KEY_LEFTCTRL,
                KeyCode::KEY_LEFTSHIFT,
                KeyCode::KEY_LEFTALT
            ]
        );
    }

    #[test]
    fn hid_usages_map_letters_navigation_and_function_keys() {
        assert_eq!(hid_usage_to_linux(0x04), Some(KeyCode::KEY_A));
        assert_eq!(hid_usage_to_linux(0x50), Some(KeyCode::KEY_LEFT));
        assert_eq!(hid_usage_to_linux(0x3a), Some(KeyCode::KEY_F1));
        assert_eq!(hid_usage_to_linux(0x6f), Some(KeyCode::KEY_F20));
        assert_eq!(hid_usage_to_linux(0x46), Some(KeyCode::KEY_SYSRQ));
        assert_eq!(hid_usage_to_linux(0x49), Some(KeyCode::KEY_INSERT));
        assert_eq!(hid_usage_to_linux(0x56), Some(KeyCode::KEY_KPMINUS));
        assert_eq!(hid_usage_to_linux(0x57), Some(KeyCode::KEY_KPPLUS));
        assert_eq!(hid_usage_to_linux(0x58), Some(KeyCode::KEY_KPENTER));
        assert_eq!(hid_usage_to_linux(0x59), Some(KeyCode::KEY_KP1));
        assert_eq!(hid_usage_to_linux(0x62), Some(KeyCode::KEY_KP0));
        assert_eq!(hid_usage_to_linux(0x67), Some(KeyCode::KEY_KPEQUAL));
        assert_eq!(hid_usage_to_linux(0xff), None);
    }

    /// Otherwise the kernel drops the event and the shortcut silently does nothing.
    #[test]
    fn every_shortcut_usage_maps_to_a_registered_key() {
        for code in 0..=u8::MAX {
            if KeyboardUsage::try_new(code).is_err() {
                continue;
            }
            let key = hid_usage_to_linux(code);
            assert!(key.is_some(), "usage {code:#04x} has no evdev code");
            assert!(
                key.is_some_and(|key| KEY_CAPABILITIES.contains(&key)),
                "usage {code:#04x} maps to {key:?}, which the uinput device does not register"
            );
        }
    }

    /// `BrowserBack` and `Redo` differ from macOS/Windows by design, so each
    /// backend pins its own rows.
    #[test]
    fn combo_table_pins_representative_shortcuts() {
        assert_eq!(combo(Shortcut::Copy).rendered_label(), "Ctrl+C");
        assert_eq!(combo(Shortcut::Redo).rendered_label(), "Ctrl+Shift+Z");
        assert_eq!(combo(Shortcut::BrowserBack).rendered_label(), "Alt+Left");
        assert_eq!(combo(Shortcut::NextTab).rendered_label(), "Ctrl+Tab");
        // An unresolved table entry makes a `Shortcut` silently no-op instead of
        // pressing anything (see `press_combo`'s warn-and-drop path). Iterates
        // `Shortcut::ALL` rather than a hand-copied list, so a newly added variant is
        // checked here automatically.
        for &shortcut in Shortcut::ALL {
            let key = combo(shortcut).key().code();
            assert!(
                hid_usage_to_linux(key).is_some(),
                "{shortcut:?} table entry has no Linux keycode mapping"
            );
        }
    }

    #[test]
    fn hyprland_gate_is_signature_only() {
        assert!(!hyprland_session_from_signature(None));
        assert!(!hyprland_session_from_signature(Some("")));
        assert!(hyprland_session_from_signature(Some(
            "wayland-1_1234567890_1111111111"
        )));
    }

    #[test]
    fn hyprland_launchpad_maps_to_absolute_omarchy_menu_toggle() {
        let (helper, fallback) = hyprland_helper(NativeAction::LaunchpadShow)
            .expect("LaunchpadShow must have a Hyprland helper");
        assert_eq!(helper.program, "omarchy-menu");
        assert_eq!(helper.args, ["toggle"]);
        assert_eq!(HELPER_PREFIXES, ["/usr/bin", "/usr/local/bin"]);
        assert_eq!(fallback.modifiers, [KeyCode::KEY_LEFTMETA]);
        assert_eq!(fallback.key, KeyCode::KEY_SPACE);
    }

    #[test]
    fn hyprland_desktops_map_to_hyprctl_workspace() {
        let (next, next_fallback) = hyprland_helper(NativeAction::NextDesktop)
            .expect("NextDesktop must have a Hyprland helper");
        assert_eq!(next.program, "hyprctl");
        assert_eq!(next.args, ["dispatch", "workspace", "e+1"]);
        assert_eq!(
            next.retry_args,
            Some(&["dispatch", r#"hl.dsp.focus({ workspace = "e+1" })"#][..])
        );
        assert_eq!(next_fallback.modifiers, [KeyCode::KEY_LEFTMETA]);
        assert_eq!(next_fallback.key, KeyCode::KEY_TAB);

        let (prev, prev_fallback) = hyprland_helper(NativeAction::PreviousDesktop)
            .expect("PreviousDesktop must have a Hyprland helper");
        assert_eq!(prev.program, "hyprctl");
        assert_eq!(prev.args, ["dispatch", "workspace", "e-1"]);
        assert_eq!(
            prev.retry_args,
            Some(&["dispatch", r#"hl.dsp.focus({ workspace = "e-1" })"#][..])
        );
        assert_eq!(
            prev_fallback.modifiers,
            [KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTSHIFT]
        );
        assert_eq!(prev_fallback.key, KeyCode::KEY_TAB);
    }

    #[test]
    fn a_failed_helper_run_is_retried_once_with_its_retry_args() {
        let sh = Path::new("/bin/sh");
        let spawn = |code: &str| {
            Command::new(sh)
                .args(["-c", &format!("exit {code}")])
                .spawn()
                .expect("spawn /bin/sh")
        };
        assert!(wait_with_retry(spawn("0"), sh, None));
        // A successful first run must not run the retry: here it would hang
        // until the helper timeout, so returning at once proves it was skipped.
        let started = std::time::Instant::now();
        assert!(wait_with_retry(spawn("0"), sh, Some(&["-c", "sleep 10"])));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(!wait_with_retry(spawn("7"), sh, None));
        assert!(wait_with_retry(spawn("7"), sh, Some(&["-c", "exit 0"])));
        assert!(!wait_with_retry(spawn("7"), sh, Some(&["-c", "exit 7"])));
    }

    #[test]
    fn hyprland_mac_only_natives_stay_skipped() {
        assert_eq!(hyprland_helper(NativeAction::MissionControl), None);
        assert_eq!(hyprland_helper(NativeAction::AppExpose), None);
        assert_eq!(hyprland_helper(NativeAction::ShowDesktop), None);
        assert_eq!(hyprland_helper(NativeAction::LockScreen), None);
        assert_eq!(hyprland_helper(NativeAction::Screenshot), None);
    }

    #[test]
    fn hyprland_lock_uses_omarchy_helper_not_logind() {
        let helper = hyprland_lock_helper();
        assert_eq!(helper.program, "omarchy-system-lock");
        assert_eq!(helper.args, [] as [&str; 0]);
        assert_eq!(HELPER_PREFIXES, ["/usr/bin", "/usr/local/bin"]);
    }

    #[test]
    fn hyprland_lock_fallback_is_never_super_l() {
        let hyprland = hyprland_lock_fallback_chord();
        assert_eq!(
            hyprland.modifiers,
            [KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTCTRL]
        );
        assert_eq!(hyprland.key, KeyCode::KEY_L);

        let generic = generic_linux_lock_fallback_chord();
        assert_eq!(generic.modifiers, [KeyCode::KEY_LEFTMETA]);
        assert_eq!(generic.key, KeyCode::KEY_L);
        assert_ne!(hyprland.modifiers, generic.modifiers);
    }

    #[test]
    fn allowlisted_helpers_are_absolute_and_reject_path_escape() {
        let dir =
            std::env::temp_dir().join(format!("openlogi-inject-allowlist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp allowlist dir");
        let helper = dir.join("omarchy-menu");
        std::fs::write(&helper, []).expect("placeholder helper file");

        let prefix = dir.to_str().expect("utf-8 temp path");
        let resolved = resolve_allowlisted_under("omarchy-menu", &[prefix]);
        assert_eq!(resolved.as_deref(), Some(helper.as_path()));
        assert!(resolved.expect("resolved helper").is_absolute());
        assert_eq!(
            resolve_allowlisted_under("../omarchy-menu", &[prefix]),
            None
        );
        assert_eq!(
            resolve_allowlisted_under("omarchy-menu/../../bin/sh", &[prefix]),
            None
        );
        assert_eq!(
            resolve_allowlisted_under("omarchy-menu", &["/no/such/openlogi-prefix"]),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gnome_detection_matches_on_current_desktop_case_insensitively() {
        for (value, expected) in [
            ("GNOME", true),
            ("ubuntu:GNOME", true),
            ("gnome-classic", true),
            ("KDE", false),
            ("", false),
        ] {
            assert_eq!(
                super::desktop_is_gnome(value),
                expected,
                "XDG_CURRENT_DESKTOP={value:?}"
            );
        }
    }

    #[test]
    fn capture_region_mods_picks_the_desktops_chord() {
        assert_eq!(capture_region_mods(None), vec![]);
        assert_eq!(capture_region_mods(Some("gnome")), vec![]);
        assert_eq!(capture_region_mods(Some("unity")), vec![]);
        assert_eq!(
            capture_region_mods(Some("x-cinnamon")),
            vec![KeyCode::KEY_LEFTSHIFT]
        );
        assert_eq!(
            capture_region_mods(Some("mate")),
            vec![KeyCode::KEY_LEFTSHIFT]
        );
        assert_eq!(
            capture_region_mods(Some("xfce")),
            vec![KeyCode::KEY_LEFTSHIFT]
        );
        assert_eq!(
            capture_region_mods(Some("kde")),
            vec![KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTSHIFT]
        );
        // GNOME-on-Ubuntu reports "ubuntu:gnome" — the compound string must
        // still resolve to the GNOME (no-op) branch, not fall through.
        assert_eq!(capture_region_mods(Some("ubuntu:gnome")), vec![]);
    }

    #[test]
    fn desktop_switch_mods_picks_the_desktops_chord() {
        let ctrl_alt: &[KeyCode] = &[KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTALT];
        let super_ctrl: &[KeyCode] = &[KeyCode::KEY_LEFTMETA, KeyCode::KEY_LEFTCTRL];
        for (desktop, expected) in [
            (None, ctrl_alt),
            (Some("gnome"), ctrl_alt),
            (Some("ubuntu:gnome"), ctrl_alt),
            (Some("cosmic"), super_ctrl),
            // Any entry of the colon-separated list selects COSMIC's chord...
            (Some("pop:cosmic"), super_ctrl),
            // ...but only a whole entry, not a substring of another name.
            (Some("cosmic-like"), ctrl_alt),
            // KWin binds Ctrl+Meta+←/→, not GNOME's Ctrl+Alt (#2487). This is
            // the chord KDE presses when the KWin D-Bus call is not handled.
            (Some("kde"), super_ctrl),
            (Some("kde-like"), ctrl_alt),
        ] {
            assert_eq!(
                desktop_switch_mods(desktop),
                expected,
                "XDG_CURRENT_DESKTOP={desktop:?}"
            );
        }
    }

    /// Stopping a user service kills its whole cgroup, so a program started
    /// from one needs a scope of its own; started from anywhere else it does
    /// not.
    #[test]
    fn only_a_user_service_needs_a_scope_for_its_programs() {
        let user = "/user.slice/user-1000.slice/user@1000.service";
        let cases = [
            (
                format!("0::{user}/app.slice/openlogi-agent.service\n"),
                true,
            ),
            // Hybrid hierarchy: the unified line is the one that counts.
            (
                format!("1:name=systemd:/x\n0::{user}/app.slice/openlogi-agent.service\n"),
                true,
            ),
            (
                format!("0::{user}/app.slice/app-org.kde.konsole-12.scope\n"),
                false,
            ),
            // The user manager itself, and a system service.
            (format!("0::{user}\n"), false),
            (
                "0::/system.slice/openlogi-agent.service\n".to_owned(),
                false,
            ),
            // No unified line at all.
            (
                format!("1:name=systemd:{user}/app.slice/a.service\n"),
                false,
            ),
            (String::new(), false),
        ];
        for (cgroup, expected) in cases {
            assert_eq!(runs_as_user_service(&cgroup), expected, "{cgroup:?}");
        }
    }

    /// The program the agent starts shares no descriptor with it beyond
    /// stdio, even one the agent opened without close-on-exec, its stderr is
    /// its own journal stream when journald runs (the agent's otherwise),
    /// and it leads its own process group.
    #[test]
    #[expect(
        unsafe_code,
        reason = "dup(2) makes the inheritable descriptor the test needs; std only makes close-on-exec ones"
    )]
    fn a_started_program_inherits_no_agent_descriptor() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

        let dir = TempDir::new("inherit");
        let held_path = dir.0.join("held-by-the-agent");
        let file = std::fs::File::create(&held_path).unwrap();
        // SAFETY: `file` is open for the duration of the call; `dup` returns
        // a new descriptor without close-on-exec, or -1.
        let raw = unsafe { libc::dup(file.as_raw_fd()) };
        assert!(raw > 2, "dup failed");
        // SAFETY: `raw` is a fresh descriptor this test alone owns.
        let inheritable = unsafe { OwnedFd::from_raw_fd(raw) };
        let held = std::fs::read_link(format!("/proc/self/fd/{raw}")).unwrap();
        assert_eq!(held, held_path);

        let mut program = super::super::detach::user_program("/bin/sleep");
        program.arg("30");
        let mut child = program.spawn().unwrap();
        let proc_dir = PathBuf::from(format!("/proc/{}", child.id()));
        // What each of the child's descriptors resolves to. The program may
        // open and close files of its own while it starts (its loader, its
        // locale), so a descriptor can vanish between the listing and the
        // read; only the agent's file must never be among them.
        let links: Vec<(String, PathBuf)> = std::fs::read_dir(proc_dir.join("fd"))
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let link = std::fs::read_link(entry.path()).ok()?;
                Some((entry.file_name().to_string_lossy().into_owned(), link))
            })
            .collect();
        let child_stderr = std::fs::read_link(proc_dir.join("fd/2")).unwrap();
        let own_stderr = std::fs::read_link("/proc/self/fd/2").unwrap();
        let stat = std::fs::read_to_string(proc_dir.join("stat")).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        drop(inheritable);

        assert!(
            links.iter().all(|(_, link)| *link != held),
            "the agent's descriptor crossed the exec: {links:?}"
        );
        for stdio in ["0", "1", "2"] {
            assert!(
                links.iter().any(|(fd, _)| fd == stdio),
                "fd {stdio} missing: {links:?}"
            );
        }
        if Path::new("/run/systemd/journal/stdout").exists() {
            assert!(
                child_stderr.to_string_lossy().starts_with("socket:") && child_stderr != own_stderr,
                "stderr is a journal stream of its own: {child_stderr:?}"
            );
        } else {
            assert_eq!(
                child_stderr, own_stderr,
                "without journald stderr is the agent's"
            );
        }
        // Fields after the command name: state, ppid, pgrp, session.
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .collect();
        assert_eq!(fields[2], child.id().to_string(), "process group");
    }

    /// A spawn skips the handshake only while the scope worker is still on
    /// a request whose program stopped waiting, and never once the worker is
    /// done: the state is derived from the worker's own record, so a timeout
    /// elsewhere cannot latch it.
    #[test]
    fn the_scope_worker_stalls_only_while_it_holds_a_lapsed_request() {
        let start = std::time::Instant::now();
        let deadline = start + super::SCOPE_WAIT;
        let mut worker = super::ScopeWorker::default();
        assert!(!worker.stalled(start), "idle");
        assert!(!worker.stalled(deadline), "idle, any time");

        worker.begin(deadline);
        assert!(
            !worker.stalled(start),
            "on a request its program still waits for"
        );
        assert!(worker.stalled(deadline), "its program stopped waiting");
        assert!(worker.stalled(deadline + super::SCOPE_WAIT), "still on it");

        worker.end();
        assert!(!worker.stalled(deadline), "done: no longer stalled");
        assert!(
            !worker.stalled(deadline + super::SCOPE_WAIT),
            "nothing latched"
        );

        // A later request starts its own clock.
        let next = deadline + super::SCOPE_WAIT;
        worker.begin(next);
        assert!(!worker.stalled(deadline + std::time::Duration::from_millis(1)));
        assert!(worker.stalled(next));
    }

    /// A session bus that accepts and never answers must not hold a spawn
    /// past the gate's wait, and must not hold the next spawns at all. Needs
    /// a user service and a silent socket as the bus:
    ///
    /// ```text
    /// systemd-run --user --wait --pipe \
    ///     -E DBUS_SESSION_BUS_ADDRESS=unix:path=<silent socket> -- <test binary> \
    ///     --ignored --exact inject::linux::tests::a_wedged_bus_does_not_hold_spawns --nocapture
    /// ```
    #[test]
    #[ignore = "needs a systemd user service and a silent session bus"]
    fn a_wedged_bus_does_not_hold_spawns() {
        assert!(
            *RUNS_AS_USER_SERVICE,
            "run this test under systemd-run --user --wait"
        );
        let timings: Vec<std::time::Duration> = (0..3)
            .map(|_| {
                let started = std::time::Instant::now();
                let mut child = super::super::detach::user_program("/bin/true")
                    .spawn()
                    .unwrap();
                let took = started.elapsed();
                assert!(child.wait().unwrap().success());
                took
            })
            .collect();
        println!("spawn times: {timings:?}");
        assert!(timings[0] < super::SCOPE_WAIT + std::time::Duration::from_millis(500));
        for later in &timings[1..] {
            assert!(
                *later < std::time::Duration::from_millis(500),
                "{timings:?}"
            );
        }
    }

    /// A program that forks on its first instruction keeps that child in its
    /// own scope: it enters the scope before `exec`, so stopping the agent's
    /// service reaches neither. Needs a user service around it, so run it as
    ///
    /// ```text
    /// systemd-run --user --wait --pipe -- <test binary> --ignored --exact \
    ///     inject::linux::tests::a_program_that_forks_at_once_keeps_its_child_in_its_scope --nocapture
    /// ```
    ///
    /// then check that the two printed pids outlive the service.
    #[test]
    #[ignore = "needs a systemd user service around the test process"]
    fn a_program_that_forks_at_once_keeps_its_child_in_its_scope() {
        assert!(
            *RUNS_AS_USER_SERVICE,
            "run this test under systemd-run --user --wait"
        );
        let own = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let mut program = super::super::detach::user_program("/bin/sh");
        program.arg("-c").arg("sleep 20 & exec sleep 21");
        let child = program.spawn().unwrap();
        let pid = child.id();
        let children = format!("/proc/{pid}/task/{pid}/children");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let forked: u32 = loop {
            let list = std::fs::read_to_string(&children).unwrap();
            if let Some(first) = list.split_whitespace().next() {
                break first.parse().unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the shell never forked"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let cgroup = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let (child_cgroup, forked_cgroup) = (cgroup(pid), cgroup(forked));
        println!("service cgroup: {}", own.trim());
        println!("program {pid} cgroup: {}", child_cgroup.trim());
        println!("forked child {forked} cgroup: {}", forked_cgroup.trim());
        assert!(child_cgroup.contains("/app-openlogi-"), "{child_cgroup}");
        assert_eq!(forked_cgroup, child_cgroup);
        assert_ne!(child_cgroup, own);
        // Left running on purpose: the service's stop must not reach them.
        drop(child);
    }
}
