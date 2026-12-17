//! Host pads through SDL3's gamepad API: XInput's pads, and those XInput
//! does not see, the DualShock 4 and the DualSense over USB and Bluetooth.
//! `SDL3.dll` is loaded at run time from the folder `LARP_SDL_PATH` names,
//! else from beside the executable; without it, or when SDL's gamepads do
//! not start, the pads come from XInput (`super::host`). The keyboard is
//! read as with XInput (`host::keys`).
//!
//! One thread owns SDL. It starts it, then every [`TICK`] updates the pads,
//! opens those that came and closes those that went, writes each slot's
//! state into a snapshot, and applies the motor speeds the title asked for.
//! [`Sdl::pad`] reads the snapshot and never calls SDL. Pads take the lowest
//! free slot in the order SDL lists them (the order they connected); a slot
//! is free again when its pad goes. A pad beyond the slots gets one when
//! one is free.
//!
//! SDL has no packet number: the thread counts the changes of each pad's
//! state it sees, and that count stands in for XInput's in the counters and
//! the edge lines ([`super::Packets`]): it rises by more than one between
//! two polls when the pad changed more than once between them.
//!
//! SDL's video subsystem is not started, so SDL makes no window to show;
//! its joystick code makes message-only windows, which no enumeration of
//! windows lists.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

use super::ps5_trigger::Trigger as PadEffect;
use super::{
    A, B, DOWN, KeyState, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, Motors, PADS, Packets, PadState,
    RIGHT, RIGHT_SHOULDER, RIGHT_STICK, Rumbler, Source, Ticker, UP, VIEW, X, Y, host, lock,
};

/// The thread's period. XInput is read at each poll (`super::POLL`, 4 ms);
/// a snapshot is at most this much older than SDL's state when a poll
/// reads it. Kept on a high-resolution timer (`super::Ticker`): with
/// `SDL_TIMER_RESOLUTION=0` a plain sleep could round up to 15.6 ms.
const TICK: Duration = Duration::from_millis(1);
/// How long the hub's start waits for SDL to start before it gives up on it.
const START_WAIT: Duration = Duration::from_secs(10);
/// SDL runs a rumble for a duration; the title, as XInput, sets a speed
/// that holds until the next. A speed is sent for this long and sent again
/// after [`RUMBLE_RESEND`] (SDL then only moves its end), so it holds until
/// the title changes it, and ends by itself should this thread stop.
const RUMBLE_HOLD_MS: u32 = 2000;
const RUMBLE_RESEND: Duration = Duration::from_secs(1);
/// A trigger at least this far down (of 32767) counts as down in the edge
/// lines: half way, as XInput's 128 of 255.
const TRIGGER_DOWN: i16 = 16384;

const SDL_INIT_GAMEPAD: u32 = 0x2000;

/// `SDL_GamepadButton` by position (south: Xbox A, PlayStation cross), and
/// our bit for it. Touchpad click (20) maps to `VIEW` alongside Back (4),
/// matching native PlayStation HID (`super::playstation`). Not given to the
/// title: guide, paddles, misc.
const BUTTONS: [(c_int, u32); 15] = [
    (0, A), // south
    (1, B), // east
    (2, X), // west
    (3, Y), // north
    (4, VIEW),
    (6, MENU), // start
    (7, LEFT_STICK),
    (8, RIGHT_STICK),
    (9, LEFT_SHOULDER),
    (10, RIGHT_SHOULDER),
    (11, UP),
    (12, DOWN),
    (13, LEFT),
    (14, RIGHT),
    (20, VIEW), // touchpad click
];
/// `SDL_GamepadAxis`: left x and y, right x and y, left and right trigger.
const AXES: usize = 6;

/// SDL's hints for a process that is not SDL's app, set before it starts
/// (`SDL_hints.h`).
const HINTS: [(&CStr, &CStr); 3] = [
    // SDL would set the system timer to 1 ms for the process: the title's
    // timing would then differ with SDL3.dll there or not.
    (c"SDL_TIMER_RESOLUTION", c"0"),
    // SDL would turn SIGINT and SIGTERM into a quit event nobody here reads
    // (documented for POSIX; set wherever).
    (c"SDL_NO_SIGNAL_HANDLERS", c"1"),
    // The pads are read whatever window has focus, as XInput reads them;
    // focus is the layer's to judge (the keyboard's).
    (c"SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", c"1"),
];

/// Hints that keep SDL away from Sony's pads (its HIDAPI drivers and its
/// gamepad list), so the layer's own HID reader (`playstation.rs`) owns them:
/// only that reader sends the title's adaptive-trigger effects, light bar and
/// PS5 rumble. SDL would otherwise read them first and the HID reader would
/// stand aside (larpcity/larp's docs: "Not with SDL3.dll").
const PS_TO_HID_HINTS: [(&CStr, &CStr); 3] = [
    (c"SDL_JOYSTICK_HIDAPI_PS4", c"0"),
    (c"SDL_JOYSTICK_HIDAPI_PS5", c"0"),
    (
        c"SDL_GAMECONTROLLER_IGNORE_DEVICES",
        c"0x054C/0x05C4,0x054C/0x09CC,0x054C/0x0BA0,0x054C/0x0CE6,0x054C/0x0DF2",
    ),
];

/// An explicit Native preference takes precedence over an inherited
/// LARP_DS_SDL=1. Otherwise keep SDL and disabled-reader overrides.
fn prefer_hid(mode: super::playstation::Mode, sdl_requested: bool) -> bool {
    use super::playstation::Mode;
    match mode {
        Mode::Native => true,
        Mode::Off => false,
        Mode::Auto | Mode::Both => !sdl_requested,
    }
}

fn ps_pads_to_hid() -> bool {
    prefer_hid(
        super::playstation::mode(),
        std::env::var("LARP_DS_SDL").is_ok_and(|v| v.trim() == "1"),
    )
}

type Gamepad = *mut c_void;
type Export = unsafe extern "system" fn() -> isize;

/// The SDL functions used, with their signatures from SDL 3.4's headers.
macro_rules! api {
    ($($field:ident: $name:literal => $ty:ty,)*) => {
        struct Api {
            $($field: $ty,)*
        }

        impl Api {
            fn bind(find: impl Fn(&CStr) -> Result<Export, String>) -> Result<Api, String> {
                Ok(Api {
                    $($field: {
                        let f = find($name)?;
                        // SAFETY: SDL's export of that name, of that signature.
                        unsafe { std::mem::transmute::<Export, $ty>(f) }
                    },)*
                })
            }
        }
    };
}

api! {
    get_version: c"SDL_GetVersion" => unsafe extern "C" fn() -> c_int,
    set_main_ready: c"SDL_SetMainReady" => unsafe extern "C" fn(),
    set_hint: c"SDL_SetHint" => unsafe extern "C" fn(*const c_char, *const c_char) -> bool,
    init: c"SDL_Init" => unsafe extern "C" fn(u32) -> bool,
    quit: c"SDL_Quit" => unsafe extern "C" fn(),
    get_error: c"SDL_GetError" => unsafe extern "C" fn() -> *const c_char,
    free: c"SDL_free" => unsafe extern "C" fn(*mut c_void),
    set_joystick_events_enabled: c"SDL_SetJoystickEventsEnabled" => unsafe extern "C" fn(bool),
    set_gamepad_events_enabled: c"SDL_SetGamepadEventsEnabled" => unsafe extern "C" fn(bool),
    update_gamepads: c"SDL_UpdateGamepads" => unsafe extern "C" fn(),
    get_gamepads: c"SDL_GetGamepads" => unsafe extern "C" fn(*mut c_int) -> *mut u32,
    open_gamepad: c"SDL_OpenGamepad" => unsafe extern "C" fn(u32) -> Gamepad,
    close_gamepad: c"SDL_CloseGamepad" => unsafe extern "C" fn(Gamepad),
    gamepad_connected: c"SDL_GamepadConnected" => unsafe extern "C" fn(Gamepad) -> bool,
    get_gamepad_name: c"SDL_GetGamepadName" => unsafe extern "C" fn(Gamepad) -> *const c_char,
    get_gamepad_button: c"SDL_GetGamepadButton" => unsafe extern "C" fn(Gamepad, c_int) -> bool,
    get_gamepad_axis: c"SDL_GetGamepadAxis" => unsafe extern "C" fn(Gamepad, c_int) -> i16,
    rumble_gamepad: c"SDL_RumbleGamepad" => unsafe extern "C" fn(Gamepad, u16, u16, u32) -> bool,
    rumble_gamepad_triggers: c"SDL_RumbleGamepadTriggers" => unsafe extern "C" fn(Gamepad, u16, u16, u32) -> bool,
}

impl Api {
    /// `SDL3.dll` from `LARP_SDL_PATH`'s folder or the executable's, and its
    /// path.
    fn load() -> Result<(Api, PathBuf), String> {
        let folder = match std::env::var_os("LARP_SDL_PATH").filter(|p| !p.is_empty()) {
            Some(folder) => PathBuf::from(folder),
            None => std::env::current_exe()
                .map_err(|e| format!("no SDL3.dll: the executable's folder is not known ({e})"))?
                .parent()
                .map(PathBuf::from)
                .unwrap_or_default(),
        };
        let path = folder.join("SDL3.dll");
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a terminated path.
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            return Err(format!(
                "SDL3.dll not loaded from {} ({}; LARP_SDL_PATH names its folder)",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let api = Api::bind(|name| {
            // SAFETY: a loaded module and a terminated name.
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }
                .ok_or_else(|| format!("{} has no {}", path.display(), name.to_string_lossy()))
        })?;
        Ok((api, path))
    }

    /// SDL's message for the last error on this thread.
    fn error(&self) -> String {
        // SAFETY: SDL's own string, valid until its next call on this thread.
        unsafe { text((self.get_error)()) }
    }

    /// The pads SDL lists now, in the order they connected; `None` when SDL
    /// fails to say.
    fn gamepads(&self) -> Option<Vec<u32>> {
        let mut count = 0;
        // SAFETY: room for the count.
        let list = unsafe { (self.get_gamepads)(&mut count) };
        if list.is_null() {
            return None;
        }
        // SAFETY: SDL's array of `count` ids, freed with SDL_free.
        let ids = unsafe { std::slice::from_raw_parts(list, count.max(0) as usize) }.to_vec();
        // SAFETY: as above.
        unsafe { (self.free)(list.cast()) };
        Some(ids)
    }
}

/// A C string of SDL's, or "" for none.
///
/// # Safety
/// `s` is null or a terminated string.
unsafe fn text(s: *const c_char) -> String {
    if s.is_null() {
        String::new()
    } else {
        // SAFETY: the caller's.
        unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
    }
}

fn is_playstation_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("dualsense")
        || lower.contains("dualshock")
        || lower.contains("playstation")
        || lower.contains("ps5")
        || lower.contains("ps4")
        || lower.contains("sony")
}

/// A slot's pad as the poll reads it.
#[derive(Clone, Copy)]
struct Snapshot {
    id: u32,
    state: PadState,
    /// What is down, in [`Packets`]' layout.
    down: u32,
    /// The changes of the slot's state the thread has seen.
    changes: u32,
    /// Whether this pad is a PlayStation controller (DualSense / DualShock 4).
    is_playstation: bool,
}

/// Fork: the title's trigger levels (`SetRumble`'s third and fourth level),
/// left in the high word and right in the low, for the pads SDL drives: an
/// Xbox pad's impulse triggers (`SDL_RumbleGamepadTriggers`). The thread
/// sends a change at its next tick and holds a level as it holds the
/// motors' ([`RUMBLE_HOLD_MS`], [`RUMBLE_RESEND`]); 0 stops.
static TRIGGER_LEVELS: AtomicU32 = AtomicU32::new(0);

/// The title asked for these trigger levels (0 to 1 each).
pub(super) fn set_trigger_levels(left: f32, right: f32) {
    let speed = |level: f32| u32::from((level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16);
    let packed = (speed(left) << 16) | speed(right);
    TRIGGER_LEVELS.store(packed, Ordering::Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if packed != 0 && !SAID.swap(true, Ordering::Relaxed) {
        tracing::info!(left = f64::from(left), right = f64::from(right), "host pads (fork): the title asked for trigger rumble (said once)");
    }
}

/// Feedback was muted: the triggers stop at the thread's next tick.
pub(super) fn clear_trigger_levels() {
    TRIGGER_LEVELS.store(0, Ordering::Relaxed);
}

/// Fork: the title drives the triggers with the PS5 build's adaptive-trigger
/// effects (`super::ps5_trigger`), not with `SetRumble`'s trigger levels
/// (they stayed 0 through driving and shooting on an Xbox pad). With no
/// PlayStation pad taking them, the effects the title sets
/// (`super::playstation`'s apply hook) are kept here, left then right, and the
/// thread turns them into trigger rumble on the pads SDL drives
/// ([`effect_level`]). `LARP_XBOX_TRIGGER_EFFECTS=0` turns that off.
static TRIGGER_EFFECTS: Mutex<[PadEffect; 2]> = Mutex::new([PadEffect::Off; 2]);

/// Whether the title's trigger effects become trigger rumble on SDL's pads.
pub(super) fn host_trigger_effects() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("LARP_XBOX_TRIGGER_EFFECTS")
            .is_ok_and(|v| matches!(v.trim(), "0" | "off" | "false"));
        tracing::info!(
            on,
            "host pads (fork): the title's PS5 trigger effects as trigger rumble on SDL's pads (LARP_XBOX_TRIGGER_EFFECTS)"
        );
        on
    })
}

/// The title set `effect` on a trigger (`side` 0 left, 1 right).
pub(super) fn set_trigger_effect(side: usize, effect: PadEffect) {
    let mut effects = lock(&TRIGGER_EFFECTS);
    if side < 2 && effects[side] != effect {
        effects[side] = effect;
        // Each distinct effect is said once (64 at most): what a weapon or
        // a vehicle asks for is read from the log.
        static SEEN: Mutex<Vec<(usize, PadEffect)>> = Mutex::new(Vec::new());
        if effect != PadEffect::Off {
            let mut seen = lock(&SEEN);
            if seen.len() < 64 && !seen.contains(&(side, effect)) {
                seen.push((side, effect));
                tracing::info!(side, ?effect, "host pads (fork): the title set a trigger effect (each distinct one said once)");
            }
        }
    }
}

/// How long a weapon effect's give-way is felt as a kick.
const WEAPON_PULSE: Duration = Duration::from_millis(70);
/// The least time between two changes of a pad's trigger rumble (a stop is
/// sent at once): each is a write to the pad on the thread that reads it.
const TRIGGER_MIN_GAP: Duration = Duration::from_millis(15);

/// How the title's resistance effects are felt, and how strong
/// (`LARP_XBOX_TRIGGER_FEEDBACK`: `bump`, the default, a kick as the trigger
/// meets more resistance; `hold`, a rumble while it is held against some;
/// `both`; `off`. `LARP_XBOX_TRIGGER_GAIN`: a percentage on the resistance's
/// own strength, 150 unless set, 50 to 800). `test`: the first full pull of a
/// trigger buzzes it (`LARP_XBOX_TRIGGER_TEST=0` turns that off).
struct FxConfig {
    bump: bool,
    hold: bool,
    gain: u32,
    test: bool,
}

fn fx_config() -> &'static FxConfig {
    static CONFIG: std::sync::OnceLock<FxConfig> = std::sync::OnceLock::new();
    CONFIG.get_or_init(|| {
        let word = std::env::var("LARP_XBOX_TRIGGER_FEEDBACK").unwrap_or_default();
        let word = word.trim().to_ascii_lowercase();
        let (bump, hold) = match word.as_str() {
            "off" | "0" => (false, false),
            "hold" => (false, true),
            "both" => (true, true),
            _ => (true, false),
        };
        let gain = std::env::var("LARP_XBOX_TRIGGER_GAIN")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(150)
            .clamp(50, 800);
        let test = !std::env::var("LARP_XBOX_TRIGGER_TEST").is_ok_and(|v| matches!(v.trim(), "0" | "off" | "false"));
        tracing::info!(
            bump,
            hold,
            gain,
            test,
            "host pads (fork): resistance effects as trigger rumble (LARP_XBOX_TRIGGER_FEEDBACK, LARP_XBOX_TRIGGER_GAIN, LARP_XBOX_TRIGGER_TEST)"
        );
        FxConfig { bump, hold, gain, test }
    })
}

/// The resistance (0 to 8) `effect` puts on a trigger in `zone`.
fn resistance(effect: PadEffect, zone: u8) -> u8 {
    match effect {
        PadEffect::Feedback { position, strength } => {
            if zone >= position.min(9) { strength.min(8) } else { 0 }
        }
        PadEffect::MultiFeedback(strengths) => strengths[usize::from(zone.min(9))].min(8),
        PadEffect::Slope { start, end, start_strength, end_strength } => {
            let (start, end) = (start.min(9), end.min(9));
            if zone < start {
                0
            } else if zone >= end || end <= start {
                end_strength.min(8)
            } else {
                let (from, to) = (i32::from(start_strength), i32::from(end_strength));
                (from + (to - from) * i32::from(zone - start) / i32::from(end - start)).clamp(0, 8) as u8
            }
        }
        _ => 0,
    }
}

/// What a pad's trigger keeps between ticks for [`effect_level`].
#[derive(Clone, Copy, Default)]
struct Pulse {
    /// The resistance the trigger met at the last tick (0 while released).
    resist: u8,
    /// The zone (0 to 9) the trigger was in at the last tick.
    zone: u8,
    /// A kick being played: until when, and how strong.
    until: Option<Instant>,
    strength: u16,
}

/// The trigger rumble for `effect` with the trigger at `axis` (0 to 32767):
/// a vibration is felt at its amplitude while the trigger is held in its
/// zones; a weapon's resistance giving way is a short kick as the trigger
/// passes its end; plain resistance has nothing like it on these pads.
fn effect_level(effect: PadEffect, axis: i16, pulse: &mut Pulse, now: Instant) -> u16 {
    let zone = ((i32::from(axis.max(0)) * 10) / 32768).min(9) as u8;
    let pressed = axis > 1500;
    let scale = |v: u8| (u32::from(v.min(8)) * u32::from(u16::MAX) / 8) as u16;
    let level = match effect {
        PadEffect::Vibration { position, amplitude, .. } => {
            if pressed && zone >= position.min(9) { scale(amplitude) } else { 0 }
        }
        PadEffect::MultiVibration { amplitudes, .. } => {
            if pressed { scale(amplitudes[usize::from(zone)]) } else { 0 }
        }
        PadEffect::Weapon { end, strength, .. } => {
            let end = end.min(9);
            if pulse.zone < end && zone >= end {
                pulse.until = Some(now + WEAPON_PULSE);
                // The title's strengths are low (2 of 8 on a pistol): with
                // the resistance's gain, as that kick is.
                let gain = fx_config().gain;
                pulse.strength = (u32::from(scale(strength)) * gain / 100).min(u32::from(u16::MAX)) as u16;
            }
            0
        }
        PadEffect::Off
        | PadEffect::Feedback { .. }
        | PadEffect::MultiFeedback(_)
        | PadEffect::Slope { .. } => 0,
    };
    // Resistance: a kick as it rises under the finger, and with `hold` a
    // rumble while the trigger is held against it.
    let config = fx_config();
    let met = if pressed { resistance(effect, zone) } else { 0 };
    let boosted = |v: u8| (u32::from(scale(v)) * config.gain / 100).min(u32::from(u16::MAX)) as u16;
    if config.bump && met > pulse.resist {
        pulse.until = Some(now + WEAPON_PULSE);
        pulse.strength = boosted(met);
    }
    let level = if config.hold && met > 0 { level.max(boosted(met) / 3) } else { level };
    pulse.resist = met;
    pulse.zone = zone;
    let kick = match pulse.until {
        Some(until) if now < until => pulse.strength,
        Some(_) => {
            pulse.until = None;
            0
        }
        None => 0,
    };
    level.max(kick)
}

/// Between the thread and the source.
struct Shared {
    pads: Mutex<[Option<Snapshot>; PADS]>,
    /// The motor speeds the title asked for last per slot (low, high) that
    /// the thread has not sent yet.
    rumble: Mutex<[Option<Motors>; PADS]>,
}

/// The source: SDL's pads, the keyboard as with XInput.
pub(super) struct Sdl {
    shared: Arc<Shared>,
    packets: Packets,
}

impl Source for Sdl {
    fn pad(&mut self, slot: usize) -> Option<(PadState, u32)> {
        let Some(pad) = lock(&self.shared.pads)[slot] else {
            self.packets.gone(slot);
            return None;
        };
        self.packets.read(slot, pad.changes, pad.down);
        Some((pad.state, pad.id))
    }

    fn pad_is_playstation(&self, slot: usize) -> bool {
        lock(&self.shared.pads)[slot].is_some_and(|p| p.is_playstation)
    }

    fn keys(&mut self) -> Vec<KeyState> {
        host::keys()
    }

    /// Leaves the speeds for the thread, which owns SDL.
    fn rumbler(&self) -> Rumbler {
        let shared = self.shared.clone();
        Box::new(move |slot, request| lock(&shared.rumble)[slot] = Some(request))
    }
}

/// Starts SDL on a thread of its own and, once its gamepads run and the pads
/// there are open, the source over them; why not, when it does not start.
pub(super) fn start() -> Result<Box<dyn Source>, String> {
    let shared = Arc::new(Shared {
        pads: Mutex::new([None; PADS]),
        rumble: Mutex::new([None; PADS]),
    });
    // Unbuffered: a thread that starts after the wait gave up finds no one
    // to tell, and stops SDL.
    let (ready, started) = std::sync::mpsc::sync_channel(0);
    let theirs = shared.clone();
    std::thread::spawn(move || {
        larp_tracy::thread_name("gameinput: sdl");
        run(ready, &theirs);
    });
    match started.recv_timeout(START_WAIT) {
        Ok(Ok(what)) => {
            tracing::info!("host pads: from {what}");
            Ok(Box::new(Sdl {
                shared,
                packets: Packets::default(),
            }))
        }
        Ok(Err(why)) => Err(why),
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "SDL's gamepads did not start within {} s",
            START_WAIT.as_secs()
        )),
        Err(RecvTimeoutError::Disconnected) => Err("SDL's thread ended before SDL started".into()),
    }
}

/// SDL loaded, its hints set and its gamepads started.
fn sdl() -> Result<(Api, String), String> {
    let (api, path) = Api::load()?;
    // SAFETY: SDL's functions, called on the one thread that calls SDL, with
    // terminated strings.
    unsafe {
        // SDL_Init refuses a process whose entry point is not SDL's without it.
        (api.set_main_ready)();
        for (name, value) in HINTS {
            (api.set_hint)(name.as_ptr(), value.as_ptr());
        }
        if ps_pads_to_hid() {
            for (name, value) in PS_TO_HID_HINTS {
                (api.set_hint)(name.as_ptr(), value.as_ptr());
            }
            tracing::info!("host pads: PlayStation pads left to the HID reader (adaptive triggers, light bar, rumble). LARP_DS_SDL=1 selects SDL in Auto or Both mode only");
        }
        if !(api.init)(SDL_INIT_GAMEPAD) {
            let why = api.error();
            (api.quit)();
            return Err(format!("SDL's gamepads did not start: {why}"));
        }
        // Nothing reads SDL's events here: the state is read from the pads.
        (api.set_joystick_events_enabled)(false);
        (api.set_gamepad_events_enabled)(false);
    }
    // SAFETY: as above.
    let version = unsafe { (api.get_version)() };
    let what = format!(
        "SDL {}.{}.{} ({})",
        version / 1_000_000,
        version / 1000 % 1000,
        version % 1000,
        path.display()
    );
    Ok((api, what))
}

/// A pad SDL opened, in a slot.
struct Pad {
    id: u32,
    gamepad: Gamepad,
    name: String,
    raw: Raw,
    /// The speeds being held, and when they were last sent.
    rumble: Option<(Motors, Instant)>,
    /// Fork: the trigger levels being held ([`TRIGGER_LEVELS`]'s packing),
    /// and when they were last sent.
    triggers: Option<(u32, Instant)>,
    /// Fork: each trigger's state for the title's effects, left then right.
    trigger_fx: [Pulse; 2],
    /// Fork: the test buzz being played, until when.
    trigger_test: Option<Instant>,
}

/// A pad's state as SDL gives it: our button bits, the axes.
#[derive(Clone, Copy, Default, PartialEq)]
struct Raw {
    buttons: u32,
    axes: [i16; AXES],
}

fn buttons_from(mut pressed: impl FnMut(c_int) -> bool) -> u32 {
    BUTTONS
        .iter()
        .filter(|&&(button, _)| pressed(button))
        .fold(0, |all, (_, bit)| all | bit)
}

impl Raw {
    fn read(api: &Api, gamepad: Gamepad) -> Raw {
        // SAFETY: an open gamepad and SDL's button and axis numbers.
        unsafe {
            Raw {
                buttons: buttons_from(|button| (api.get_gamepad_button)(gamepad, button)),
                axes: std::array::from_fn(|axis| (api.get_gamepad_axis)(gamepad, axis as c_int)),
            }
        }
    }

    /// Raw values, no dead zone, as XInput's (`host::convert`): sticks -1
    /// to 1 with up positive (SDL's y is positive down), triggers 0 to 1.
    fn state(&self) -> PadState {
        let [
            left_x,
            left_y,
            right_x,
            right_y,
            left_trigger,
            right_trigger,
        ] = self.axes.map(f32::from);
        let stick = |v: f32| (v / 32767.0).clamp(-1.0, 1.0);
        let trigger = |v: f32| (v / 32767.0).clamp(0.0, 1.0);
        PadState {
            buttons: self.buttons,
            left_trigger: trigger(left_trigger),
            right_trigger: trigger(right_trigger),
            left_x: stick(left_x),
            left_y: stick(-left_y),
            right_x: stick(right_x),
            right_y: stick(-right_y),
        }
    }

    /// What is down, in [`Packets`]' layout: XInput's button bits, the
    /// triggers past half way above them.
    fn down(&self) -> u32 {
        u32::from(host::xinput_buttons(self.buttons))
            | u32::from(self.axes[4] >= TRIGGER_DOWN) << 16
            | u32::from(self.axes[5] >= TRIGGER_DOWN) << 17
    }
}

/// What the thread keeps across ticks.
struct Thread<'a> {
    api: Api,
    shared: &'a Shared,
    pads: [Option<Pad>; PADS],
    /// Per slot, the changes of its state seen, a pad coming counting as
    /// one: it only rises, whichever pad is in the slot.
    changes: [u32; PADS],
    /// Pads SDL did not open, not tried again while it lists them.
    refused: Vec<u32>,
    /// SDL refused a rumble (said once).
    rumble_refused: bool,
    /// Fork: SDL refused a trigger rumble: not asked again before this time
    /// (a pad SDL has not matched to its Windows.Gaming.Input twin yet
    /// refuses until a button is pressed), and how often that was said.
    trigger_retry: Option<Instant>,
    trigger_refusals: u32,
    /// Fork: a trigger rumble was sent (said once).
    trigger_sent: bool,
    /// Fork: the test buzz was started (or is off).
    trigger_tested: bool,
}

/// The thread that owns SDL: starts it, tells `ready` how it went, then
/// ticks for as long as the process runs.
fn run(ready: SyncSender<Result<String, String>>, shared: &Shared) {
    let (api, what) = match sdl() {
        Ok(started) => started,
        Err(why) => {
            let _ = ready.send(Err(why));
            return;
        }
    };
    let mut thread = Thread {
        api,
        shared,
        pads: [const { None }; PADS],
        changes: [0; PADS],
        refused: Vec::new(),
        rumble_refused: false,
        trigger_retry: None,
        trigger_refusals: 0,
        trigger_sent: false,
        trigger_tested: false,
    };
    // The first poll sees the pads there are.
    thread.tick();
    if ready.send(Ok(what)).is_err() {
        thread.stop();
        return;
    }
    let ticker = Ticker::new();
    loop {
        ticker.wait(TICK);
        thread.tick();
    }
}

impl Thread<'_> {
    fn tick(&mut self) {
        pump();
        // SAFETY: SDL's call, on its thread.
        unsafe { (self.api.update_gamepads)() };
        self.plug();
        self.read();
        self.rumble();
        self.triggers();
    }

    /// Closes the pads that went, opens those that came.
    fn plug(&mut self) {
        let Some(listed) = self.api.gamepads() else {
            return;
        };
        for slot in 0..PADS {
            let Some(pad) = &self.pads[slot] else {
                continue;
            };
            // SAFETY: an open gamepad.
            if listed.contains(&pad.id) && unsafe { (self.api.gamepad_connected)(pad.gamepad) } {
                continue;
            }
            tracing::info!(slot, "host pads: disconnected: {}", pad.name);
            // SAFETY: an open gamepad, closed once.
            unsafe { (self.api.close_gamepad)(pad.gamepad) };
            self.pads[slot] = None;
            lock(&self.shared.pads)[slot] = None;
        }
        self.refused.retain(|id| listed.contains(id));
        for id in listed {
            if self.refused.contains(&id) || self.pads.iter().flatten().any(|p| p.id == id) {
                continue;
            }
            let Some(slot) = self.pads.iter().position(Option::is_none) else {
                return;
            };
            // SAFETY: an id SDL listed.
            let gamepad = unsafe { (self.api.open_gamepad)(id) };
            if gamepad.is_null() {
                tracing::warn!(
                    id,
                    "host pads: SDL did not open a pad, it is left out: {}",
                    self.api.error()
                );
                self.refused.push(id);
                continue;
            }
            // SAFETY: an open gamepad; its name or null.
            let name = unsafe { text((self.api.get_gamepad_name)(gamepad)) };
            let is_playstation = is_playstation_name(&name);
            tracing::info!(slot, is_playstation, "host pads: connected: {name}");
            let raw = Raw::read(&self.api, gamepad);
            self.pads[slot] = Some(Pad {
                id,
                gamepad,
                name,
                raw,
                rumble: None,
                triggers: None,
                trigger_fx: [Pulse::default(); 2],
                trigger_test: None,
            });
            self.changes[slot] = self.changes[slot].wrapping_add(1);
            lock(&self.shared.pads)[slot] = Some(Snapshot {
                id,
                state: raw.state(),
                down: raw.down(),
                changes: self.changes[slot],
                is_playstation,
            });
        }
    }

    /// The open pads' states into the snapshot.
    fn read(&mut self) {
        let mut changed = [None; PADS];
        for (slot, pad) in self.pads.iter_mut().enumerate() {
            let Some(pad) = pad else {
                continue;
            };
            let raw = Raw::read(&self.api, pad.gamepad);
            if raw != pad.raw {
                pad.raw = raw;
                self.changes[slot] = self.changes[slot].wrapping_add(1);
                changed[slot] = Some(Snapshot {
                    id: pad.id,
                    state: raw.state(),
                    down: raw.down(),
                    changes: self.changes[slot],
                    is_playstation: is_playstation_name(&pad.name),
                });
            }
        }
        if changed.iter().any(Option::is_some) {
            let mut snapshot = lock(&self.shared.pads);
            for (slot, pad) in changed.into_iter().enumerate() {
                if pad.is_some() {
                    snapshot[slot] = pad;
                }
            }
        }
    }

    /// Sends the speeds the title asked for, and again those held (a request
    /// for an empty slot is dropped, as XInput's fails); 0, 0 stops.
    fn rumble(&mut self) {
        let asked = std::mem::take(&mut *lock(&self.shared.rumble));
        for (slot, pad) in self.pads.iter_mut().enumerate() {
            let Some(pad) = pad else {
                continue;
            };
            let held = pad
                .rumble
                .filter(|(request, sent)| {
                    request.speeds() == (0, 0) || sent.elapsed() >= RUMBLE_RESEND
                })
                .map(|(request, _)| request);
            let Some(request) = asked[slot].or(held) else {
                continue;
            };
            let speeds @ (low, high) = request.speeds();
            let stop = speeds == (0, 0);
            // SAFETY: an open gamepad.
            let sent = unsafe {
                (self.api.rumble_gamepad)(
                    pad.gamepad,
                    low,
                    high,
                    if stop { 0 } else { RUMBLE_HOLD_MS },
                )
            };
            if !sent && !self.rumble_refused {
                self.rumble_refused = true;
                tracing::warn!(
                    slot,
                    "host pads: SDL refused a rumble, the pad stays still: {}",
                    self.api.error()
                );
            }
            pad.rumble = (!stop).then(|| (request, Instant::now()));
        }
    }

    /// Fork: sends each open pad its trigger rumble when it changes, and
    /// again what is held; 0, 0 stops. A trigger's level is the greater of
    /// the title's own (`SetRumble`) and what its PS5 effect comes to with the
    /// trigger where it is ([`effect_level`]). After a refusal SDL is not
    /// asked again for two seconds (the first five refusals are said).
    fn triggers(&mut self) {
        let now = Instant::now();
        if self.trigger_retry.is_some_and(|at| now < at) {
            return;
        }
        let asked = TRIGGER_LEVELS.load(Ordering::Relaxed);
        let effects = if host_trigger_effects() && super::Feedback::current().enabled() {
            *lock(&TRIGGER_EFFECTS)
        } else {
            [PadEffect::Off; 2]
        };
        // Fork: the vehicle feedback (`crate::impulse`) reads the first pad's
        // trigger pulls as brake and gas, and its levels join the others.
        if let Some(first) = self.pads.iter().flatten().next() {
            crate::impulse::pad_triggers(
                f32::from(first.raw.axes[4].max(0)) / 32767.0,
                f32::from(first.raw.axes[5].max(0)) / 32767.0,
            );
        }
        let vehicle = if super::Feedback::current().enabled() {
            let (l, r) = crate::impulse::vehicle_levels();
            [(l.clamp(0.0, 1.0) * 65535.0) as u16, (r.clamp(0.0, 1.0) * 65535.0) as u16]
        } else {
            [0, 0]
        };
        for (slot, pad) in self.pads.iter_mut().enumerate() {
            let Some(pad) = pad else {
                continue;
            };
            let mut levels = [(asked >> 16) as u16, asked as u16];
            levels = [levels[0].max(vehicle[0]), levels[1].max(vehicle[1])];
            for side in 0..2 {
                let level = effect_level(effects[side], pad.raw.axes[4 + side], &mut pad.trigger_fx[side], now);
                levels[side] = levels[side].max(level);
            }
            // The test: the first full pull of either trigger buzzes both.
            if !self.trigger_tested && fx_config().test && pad.raw.axes[4].max(pad.raw.axes[5]) > 30000 {
                self.trigger_tested = true;
                pad.trigger_test = Some(now + Duration::from_millis(350));
                tracing::info!(slot, "host pads (fork): trigger test buzz started (first full pull)");
            }
            match pad.trigger_test {
                Some(until) if now < until => levels = [levels[0].max(45000), levels[1].max(45000)],
                Some(_) => pad.trigger_test = None,
                None => {}
            }
            let wanted = (u32::from(levels[0]) << 16) | u32::from(levels[1]);
            let send = match pad.triggers {
                Some((held, sent)) if held == wanted => wanted != 0 && sent.elapsed() >= RUMBLE_RESEND,
                Some((_, sent)) => wanted == 0 || sent.elapsed() >= TRIGGER_MIN_GAP,
                None => wanted != 0,
            };
            if !send {
                continue;
            }
            let stop = wanted == 0;
            // SAFETY: an open gamepad.
            let sent = unsafe {
                (self.api.rumble_gamepad_triggers)(
                    pad.gamepad,
                    levels[0],
                    levels[1],
                    if stop { 0 } else { RUMBLE_HOLD_MS },
                )
            };
            if !sent {
                self.trigger_retry = Some(now + Duration::from_secs(2));
                // The test buzz is armed again: it was not felt.
                pad.trigger_test = None;
                self.trigger_tested = false;
                if self.trigger_refusals < 5 {
                    self.trigger_refusals += 1;
                    tracing::warn!(
                        slot,
                        name = %pad.name,
                        "host pads (fork): SDL refused a trigger rumble (asked again in 2 s): {}",
                        self.api.error()
                    );
                }
                return;
            }
            self.trigger_retry = None;
            if !stop && !self.trigger_sent {
                self.trigger_sent = true;
                tracing::info!(slot, name = %pad.name, left = levels[0], right = levels[1], "host pads (fork): trigger rumble sent to the pad (said once)");
            }
            pad.triggers = Some((wanted, now));
        }
    }

    /// Closes the pads and stops SDL.
    fn stop(&mut self) {
        for pad in self.pads.iter_mut().filter_map(Option::take) {
            // SAFETY: an open gamepad, closed once.
            unsafe { (self.api.close_gamepad)(pad.gamepad) };
        }
        // SAFETY: SDL's call, on the thread that started it.
        unsafe { (self.api.quit)() };
    }
}

/// The messages of this thread's windows: any window SDL made on it gets
/// them here, as an app's event loop would give them.
fn pump() {
    // SAFETY: room for a message; a message taken is handed on as is.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_native_wins_over_sdl_without_changing_other_modes() {
        use super::super::playstation::Mode;
        for sdl in [false, true] {
            assert!(prefer_hid(Mode::Native, sdl));
            assert!(!prefer_hid(Mode::Off, sdl));
            assert_eq!(prefer_hid(Mode::Auto, sdl), !sdl);
            assert_eq!(prefer_hid(Mode::Both, sdl), !sdl);
        }
    }

    #[test]
    fn touchpad_click_and_back_both_map_to_view() {
        const SDL_GAMEPAD_BUTTON_BACK: c_int = 4;
        const SDL_GAMEPAD_BUTTON_TOUCHPAD: c_int = 20;

        assert_eq!(buttons_from(|b| b == SDL_GAMEPAD_BUTTON_TOUCHPAD), VIEW);
        assert_eq!(buttons_from(|b| b == SDL_GAMEPAD_BUTTON_BACK), VIEW);
        assert_eq!(
            buttons_from(|b| b == SDL_GAMEPAD_BUTTON_TOUCHPAD || b == SDL_GAMEPAD_BUTTON_BACK),
            VIEW
        );

        let raw = Raw {
            buttons: buttons_from(|b| b == SDL_GAMEPAD_BUTTON_TOUCHPAD),
            axes: [0; AXES],
        };
        assert_eq!(raw.state().buttons, VIEW);
        // XINPUT_GAMEPAD_BACK (0x0020) is reflected in edge-line `down()`.
        assert_eq!(raw.down(), 0x0020);
    }

    #[test]
    fn unmapped_sdl_buttons_do_not_leak_bits() {
        // Guide (5), Misc1 (15), Paddles (16..=19), Misc2+ (21..=25).
        assert_eq!(buttons_from(|b| matches!(b, 5 | 15..=19 | 21..=25)), 0);
        assert_eq!(buttons_from(|b| b == 0 || b == 6 || b == 20), A | MENU | VIEW);
    }
}
