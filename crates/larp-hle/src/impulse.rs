//! Vehicle feedback on the Xbox pads' impulse triggers (fork, 14/12/2026;
//! build 1.0.2.1 only, Windows only), in the style of racing games:
//!
//! - left trigger: a light hum while braking, and 15 Hz ABS pulses under hard
//!   braking that slows the car fast or lets it slide;
//! - right trigger: traction loss at launch, the drift angle, a pulse at each
//!   upshift (estimated from the speed), and a shake from a damaged engine;
//! - both: a short pulse on impacts and landings.
//!
//! The vehicle is read once per script update, on the title's script thread
//! (`crate::scripthook`): the player, the vehicle they are in, its speed, its
//! speed in its own frame, whether it is in the air, its engine health. The
//! pad's own trigger pulls are gas and brake. The levels go out with the
//! fork's other trigger levels through SDL (`modules::gameinput::sdl`), the
//! larger of the two on each side, so pads behind the stream (Vibepollo's
//! virtual Xbox pad) and with the ProPonte bridges work as before.
//!
//! Switches: `LARP_IMPULSE_VEHICLE=0` turns it off (on by default);
//! `LARP_IMPULSE_GAIN=<0..2>` scales it (1); `LARP_IMPULSE_LOG=1` writes the
//! readings and levels to the log once a second.
//!
//! Ported (GPL-3.0) from Darner (`crates/darner-hle/src/impulse.rs`,
//! github.com/tyr0nsur/Darner, commit 14db8b50), whose vehicle feedback model,
//! its defaults and the script functions it reads come from ImpulseTriggersVI
//! by okone1995 (github.com/okone1995/ImpulseTriggersVI, commit 5256d9d,
//! GPL-3.0). Changes here: the output goes through our SDL trigger path
//! instead of Windows.Gaming.Input (which wants exactly one Xbox pad), the
//! gas and brake come from that path, and Darner's F1 per-case switches are
//! left out.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use crate::scripthook::{self, Native};

const PLAYER_PED_ID: Native = Native { rva: 0x450_4480, hash: 0x6471_f11f_f69d_8a77 };
const GET_VEHICLE_PED_IS_IN: Native = Native { rva: 0x4bf_5050, hash: 0xe5d1_5782_9f6b_52fe };
const GET_ENTITY_SPEED: Native = Native { rva: 0x3c0_a900, hash: 0x5acc_207e_0494_5aef };
const GET_ENTITY_SPEED_VECTOR: Native = Native { rva: 0x3c0_a880, hash: 0x95be_623a_0d24_f67e };
const IS_ENTITY_IN_AIR: Native = Native { rva: 0x3c0_ded0, hash: 0xb68d_ff49_7791_c813 };
const GET_VEHICLE_ENGINE_HEALTH: Native = Native { rva: 0x4a8_65d0, hash: 0xbc4d_df7e_6f24_0053 };

const NATIVES: [Native; 6] = [
    PLAYER_PED_ID,
    GET_VEHICLE_PED_IS_IN,
    GET_ENTITY_SPEED,
    GET_ENTITY_SPEED_VECTOR,
    IS_ENTITY_IN_AIR,
    GET_VEHICLE_ENGINE_HEALTH,
];

/// The six functions were found where 1.0.2.1 has them.
static READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The vehicle feedback's trigger levels, f32 bits.
static VEHICLE_LT: AtomicU32 = AtomicU32::new(0);
static VEHICLE_RT: AtomicU32 = AtomicU32::new(0);
/// The first SDL pad's trigger pulls (brake, gas), f32 bits, and when they
/// were last given (ms since start; 0 = never).
static PAD_LT: AtomicU32 = AtomicU32::new(0);
static PAD_RT: AtomicU32 = AtomicU32::new(0);
static PAD_SEEN: AtomicU64 = AtomicU64::new(0);
static LOGGED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static ENGINE: RefCell<Engine> = RefCell::new(Engine::default());
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_ascii_lowercase()).filter(|v| !v.is_empty())
}

/// The feedback is wanted (`LARP_IMPULSE_VEHICLE`, on unless `0`).
pub fn wants_vehicle() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !matches!(env("LARP_IMPULSE_VEHICLE").as_deref(), Some("0" | "off" | "false" | "no")))
}

fn log_wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| matches!(env("LARP_IMPULSE_LOG").as_deref(), Some("1" | "on" | "true" | "yes")))
}

fn gain() -> f32 {
    static GAIN: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *GAIN.get_or_init(|| {
        env("LARP_IMPULSE_GAIN")
            .and_then(|v| v.replace(',', ".").parse::<f32>().ok())
            .filter(|g| g.is_finite())
            .map_or(1.0, |g| g.clamp(0.0, 2.0))
    })
}

fn start() -> Instant {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    *START
}

fn now_ms() -> u64 {
    // At least 1, so 0 can mean "never".
    start().elapsed().as_millis() as u64 + 1
}

fn load(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

/// Checks the script functions once the script update is hooked
/// (`crate::scripthook::install` first).
pub fn install() {
    if !wants_vehicle() || !cfg!(windows) {
        if !wants_vehicle() {
            tracing::info!("impulse (fork): vehicle feedback off (LARP_IMPULSE_VEHICLE=0)");
        }
        return;
    }
    let _ = start();
    if !scripthook::hooked() {
        tracing::info!("impulse (fork): vehicle feedback off (the script update is not hooked)");
        return;
    }
    if !scripthook::check(&NATIVES) {
        tracing::warn!("impulse (fork): a script function is not where 1.0.2.1 has it; vehicle feedback off");
        return;
    }
    READY.store(true, Ordering::Release);
    tracing::info!(gain = gain(), "impulse (fork): vehicle feedback on the triggers (LARP_IMPULSE_VEHICLE, LARP_IMPULSE_GAIN, LARP_IMPULSE_LOG)");
}

/// The SDL thread gives the first pad's trigger pulls (0 to 1) each pass.
pub(crate) fn pad_triggers(brake: f32, gas: f32) {
    PAD_LT.store(brake.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    PAD_RT.store(gas.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    PAD_SEEN.store(now_ms(), Ordering::Relaxed);
}

/// The vehicle feedback's trigger levels (0 to 1), for the SDL output.
pub(crate) fn vehicle_levels() -> (f32, f32) {
    if !READY.load(Ordering::Acquire) {
        return (0.0, 0.0);
    }
    (load(&VEHICLE_LT), load(&VEHICLE_RT))
}

/// After each script update: reads the player's vehicle and updates the
/// trigger levels.
pub(crate) fn tick() {
    if !READY.load(Ordering::Acquire) {
        return;
    }
    // No SDL pad read in the last second: nothing to drive.
    let seen = PAD_SEEN.load(Ordering::Relaxed);
    if seen == 0 || now_ms().saturating_sub(seen) > 1000 {
        ENGINE.with(|e| e.borrow_mut().reset());
        VEHICLE_LT.store(0, Ordering::Relaxed);
        VEHICLE_RT.store(0, Ordering::Relaxed);
        return;
    }
    // SAFETY: on the script thread, after its update; functions checked.
    let sample = unsafe {
        let ped = scripthook::call(PLAYER_PED_ID, &[]);
        if ped[0] == 0 && ped[1] == 0 {
            None
        } else {
            let vehicle = scripthook::call(GET_VEHICLE_PED_IS_IN, &[ped[0], ped[1], 0]);
            if vehicle[0] == 0 && vehicle[1] == 0 {
                Some(Sample::default())
            } else {
                let v = [vehicle[0], vehicle[1]];
                let speed = f32_low(scripthook::call(GET_ENTITY_SPEED, &v)[0]);
                let air = scripthook::call(IS_ENTITY_IN_AIR, &v)[0] & 0xff != 0;
                let health = f32_low(scripthook::call(GET_VEHICLE_ENGINE_HEALTH, &v)[0]);
                let local = scripthook::call(GET_ENTITY_SPEED_VECTOR, &[v[0], v[1], 1]);
                Some(Sample {
                    valid: true,
                    airborne: air,
                    speed,
                    local: [f32_low(local[0]), f32_low(local[0] >> 32), f32_low(local[1])],
                    // The title's scale is 0 to 1000; 1 or below is taken as 0 to 1.
                    engine_health: if health > 1.0 { health / 1000.0 } else { health },
                    throttle: load(&PAD_RT),
                    brake: load(&PAD_LT),
                    now_ms: now_ms(),
                })
            }
        }
    };
    let sample = sample.unwrap_or_default();
    let config = Config::with_gain(gain());
    let (lt, rt) = ENGINE.with(|e| e.borrow_mut().update(&sample, &config));
    VEHICLE_LT.store(lt.to_bits(), Ordering::Relaxed);
    VEHICLE_RT.store(rt.to_bits(), Ordering::Relaxed);
    if log_wanted() {
        let now = now_ms();
        if now >= LOGGED.load(Ordering::Relaxed) + 1000 {
            LOGGED.store(now, Ordering::Relaxed);
            tracing::info!(
                in_vehicle = sample.valid,
                speed = sample.speed,
                air = sample.airborne,
                health = sample.engine_health,
                throttle = sample.throttle,
                brake = sample.brake,
                local = ?sample.local,
                levels = ?(lt, rt),
                "impulse (fork): readings"
            );
        }
    }
}

fn f32_low(word: u64) -> f32 {
    f32::from_bits(word as u32)
}

/// One reading of the player's vehicle.
#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    /// The player is in a vehicle.
    valid: bool,
    airborne: bool,
    /// m/s.
    speed: f32,
    /// Speed in the vehicle's frame: right, forward, up (m/s).
    local: [f32; 3],
    /// 0 to 1.
    engine_health: f32,
    throttle: f32,
    brake: f32,
    now_ms: u64,
}

/// The feedback's tuning (the defaults of the model this is ported from).
#[derive(Clone, Copy, Debug)]
struct Config {
    gain: f32,
    brake_gain: f32,
    abs_freq_hz: f32,
    abs_min_brake: f32,
    abs_gain: f32,
    abs_min_decel: f32,
    abs_min_slip_deg: f32,
    launch_min_throttle: f32,
    launch_gain: f32,
    launch_min_speed: f32,
    launch_max_speed: f32,
    drift_min_angle: f32,
    drift_gain: f32,
    drift_min_speed: f32,
    shift_gain: f32,
    damage_gain: f32,
    impact_gain: f32,
    landing_gain: f32,
    motor_floor: f32,
    max_trigger: f32,
}

impl Config {
    fn with_gain(gain: f32) -> Self {
        Self {
            gain,
            brake_gain: 0.14,
            abs_freq_hz: 15.0,
            abs_min_brake: 0.55,
            abs_gain: 0.25,
            abs_min_decel: 3.0,
            abs_min_slip_deg: 6.0,
            launch_min_throttle: 0.75,
            launch_gain: 0.45,
            launch_min_speed: 1.0,
            launch_max_speed: 22.0,
            drift_min_angle: 8.0,
            drift_gain: 0.55,
            // About 29 km/h: below it a slow vehicle that steers by its rear
            // wheels (a forklift) slides sideways at its centre in every turn.
            drift_min_speed: 8.0,
            shift_gain: 0.28,
            damage_gain: 0.22,
            impact_gain: 0.60,
            landing_gain: 0.55,
            motor_floor: 0.08,
            max_trigger: 1.0,
        }
    }
}

/// A pulse that fades linearly from `strength` to 0 over `[start, end)`.
#[derive(Clone, Copy, Debug, Default)]
struct Pulse {
    start: u64,
    end: u64,
    strength: f32,
}

impl Pulse {
    fn at(&self, now: u64) -> f32 {
        if self.end <= self.start || now >= self.end {
            return 0.0;
        }
        let t = (now.saturating_sub(self.start)) as f32 / (self.end - self.start) as f32;
        self.strength * (1.0 - t.clamp(0.0, 1.0))
    }

    fn start(now: u64, ms: u64, strength: f32) -> Self {
        Self { start: now, end: now + ms, strength }
    }
}

/// The vehicle feedback model: trigger levels from successive readings.
#[derive(Clone, Copy, Debug, Default)]
struct Engine {
    have_prev: bool,
    prev_ms: u64,
    prev_speed: f32,
    prev_forward: f32,
    prev_vertical: f32,
    a_long: f32,
    was_air: bool,
    prev_gear: u32,
    abs_phase: f32,
    damage_phase: f32,
    shift: Pulse,
    impact: Pulse,
    landing: Pulse,
}

/// A gear guessed from the speed (m/s), for upshift pulses.
fn gear_for_speed(speed: f32) -> u32 {
    match speed {
        s if s < 5.0 => 1,
        s if s < 12.0 => 2,
        s if s < 22.0 => 3,
        s if s < 35.0 => 4,
        _ => 5,
    }
}

const TAU: f32 = std::f32::consts::TAU;

impl Engine {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// The left and right trigger levels for this reading.
    fn update(&mut self, s: &Sample, c: &Config) -> (f32, f32) {
        if !s.valid {
            self.reset();
            return (0.0, 0.0);
        }
        let [lateral, forward, vertical] = s.local;
        if !self.have_prev {
            *self = Self {
                have_prev: true,
                prev_ms: s.now_ms,
                prev_speed: s.speed,
                prev_forward: forward,
                prev_vertical: vertical,
                was_air: s.airborne,
                prev_gear: gear_for_speed(s.speed),
                ..Self::default()
            };
            return (0.0, 0.0);
        }
        let mut dt = s.now_ms.saturating_sub(self.prev_ms) as f32 / 1000.0;
        if dt <= 0.0001 || dt > 0.15 {
            dt = 1.0 / 60.0;
        }
        self.prev_ms = s.now_ms;

        let speed = s.speed.max(0.0);
        let slip = lateral.abs().atan2(forward.abs().max(2.5)).to_degrees();
        let raw_long = (forward - self.prev_forward) / dt;
        self.a_long += (raw_long.clamp(-60.0, 60.0) - self.a_long) * 0.25;

        let drop = self.prev_speed - speed;
        if !s.airborne && drop > 5.0 {
            self.impact = Pulse::start(s.now_ms, 250, c.impact_gain * (drop / 20.0).clamp(0.3, 1.0));
        }
        if self.was_air && !s.airborne {
            self.landing = Pulse::start(
                s.now_ms,
                180,
                c.landing_gain * (self.prev_vertical.abs() / 15.0).clamp(0.2, 1.0),
            );
        }
        let gear = gear_for_speed(speed);
        if gear > self.prev_gear && s.throttle > 0.25 {
            self.shift = Pulse::start(s.now_ms, 120, c.shift_gain * s.throttle);
        }
        self.prev_gear = gear;

        let throttle = s.throttle.clamp(0.0, 1.0);
        let brake = s.brake.clamp(0.0, 1.0);

        // Left: a light hum while braking, and ABS pulses.
        let mut lt = 0.0f32;
        if !s.airborne && brake > 0.18 && speed > 3.0 {
            lt = c.brake_gain * brake;
        }
        let abs = !s.airborne
            && brake > c.abs_min_brake
            && speed > 3.0
            && (self.a_long < -c.abs_min_decel || slip > c.abs_min_slip_deg);
        if abs {
            self.abs_phase += TAU * c.abs_freq_hz.max(1.0) * dt;
            if self.abs_phase > TAU {
                self.abs_phase -= TAU;
            }
            lt = lt.max(c.abs_gain * brake * (0.5 + 0.5 * self.abs_phase.sin()));
        }

        // Right: launch slip, drift, upshifts and engine damage.
        let mut rt = 0.0f32;
        if !s.airborne
            && throttle > c.launch_min_throttle
            && speed >= c.launch_min_speed
            && speed < c.launch_max_speed
            && self.a_long > 1.0
        {
            rt = rt.max(c.launch_gain * throttle * ((self.a_long - 1.0) / 5.0).clamp(0.0, 1.0));
        }
        if !s.airborne && speed > c.drift_min_speed && slip > c.drift_min_angle {
            let angle = ((slip - c.drift_min_angle) / (35.0 - c.drift_min_angle).max(1.0)).clamp(0.0, 1.0);
            rt = rt.max(c.drift_gain * angle * (speed / 15.0).clamp(0.0, 1.0));
        }
        if s.engine_health < 0.4 && throttle > 0.1 {
            self.damage_phase += TAU * 9.0 * dt;
            if self.damage_phase > TAU {
                self.damage_phase -= TAU;
            }
            rt = rt.max(
                c.damage_gain * ((0.4 - s.engine_health) / 0.4) * throttle * (0.5 + 0.5 * self.damage_phase.sin()),
            );
        }
        rt = rt.max(self.shift.at(s.now_ms));
        let both = self.impact.at(s.now_ms).max(self.landing.at(s.now_ms));
        lt = lt.max(both);
        rt = rt.max(both);

        self.prev_speed = speed;
        self.prev_forward = forward;
        self.prev_vertical = vertical;
        self.was_air = s.airborne;
        (shape(lt, c), shape(rt, c))
    }
}

/// Gain, a cut-off below 0.02, a floor the motors can be felt at, and the cap.
fn shape(v: f32, c: &Config) -> f32 {
    if v.is_nan() || v <= 0.0 || c.gain <= 0.0 {
        return 0.0;
    }
    let v = v * c.gain;
    if v < 0.02 {
        return 0.0;
    }
    v.max(c.motor_floor).clamp(0.0, c.max_trigger)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn car(ms: u64, speed: f32, forward: f32, lateral: f32, throttle: f32, brake: f32) -> Sample {
        Sample {
            valid: true,
            airborne: false,
            speed,
            local: [lateral, forward, 0.0],
            engine_health: 1.0,
            throttle,
            brake,
            now_ms: ms,
        }
    }

    fn run(samples: &[Sample]) -> Vec<(f32, f32)> {
        let mut e = Engine::default();
        let c = Config::with_gain(1.0);
        samples.iter().map(|s| e.update(s, &c)).collect()
    }

    fn car_in_air(ms: u64, speed: f32, vertical: f32) -> Sample {
        Sample { airborne: true, local: [0.0, speed, vertical], ..car(ms, speed, speed, 0.0, 0.0, 0.0) }
    }

    fn peak(samples: &[Sample]) -> (f32, f32) {
        run(samples).into_iter().fold((0.0f32, 0.0f32), |(l, r), (a, b)| (l.max(a), r.max(b)))
    }

    #[test]
    fn on_foot_and_the_first_reading_are_silent() {
        assert_eq!(run(&[Sample::default()]), [(0.0, 0.0)]);
        assert_eq!(run(&[car(0, 20.0, 20.0, 0.0, 1.0, 0.0)]), [(0.0, 0.0)]);
    }

    #[test]
    fn steady_cruise_is_silent() {
        let s: Vec<_> = (0..60).map(|i| car(i * 16, 20.0, 20.0, 0.0, 0.3, 0.0)).collect();
        assert!(run(&s).iter().all(|&m| m == (0.0, 0.0)));
    }

    #[test]
    fn light_braking_hums_the_left_trigger_only() {
        let s: Vec<_> = (0..10).map(|i| car(i * 16, 20.0, 20.0, 0.0, 0.0, 0.4)).collect();
        let last = *run(&s).last().unwrap();
        // 0.14 x 0.4 is below the floor the motor is felt at, so the floor.
        assert_eq!(last, (0.08, 0.0));
    }

    #[test]
    fn hard_braking_that_slows_the_car_pulses() {
        // 1 m/s lost per 16 ms reading: about 60 m/s² of deceleration.
        let s: Vec<_> =
            (0..40).map(|i| car(i * 16, 30.0 - i as f32, 30.0 - i as f32, 0.0, 0.0, 1.0)).collect();
        let left: Vec<f32> = run(&s).iter().skip(5).map(|m| m.0).collect();
        let (lo, hi) = left.iter().fold((f32::MAX, 0.0f32), |(a, b), &v| (a.min(v), b.max(v)));
        assert!(hi > 0.2 && hi - lo > 0.05, "ABS should pulse: {left:?}");
    }

    #[test]
    fn a_drift_rumbles_the_right_trigger() {
        let s: Vec<_> = (0..10).map(|i| car(i * 16, 15.0, 10.0, 8.0, 0.5, 0.0)).collect();
        let last = *run(&s).last().unwrap();
        assert!(last.1 > 0.2, "{last:?}");
        assert_eq!(last.0, 0.0);
    }

    #[test]
    fn a_slow_turn_sliding_at_the_centre_is_no_drift() {
        let s: Vec<_> = (0..30).map(|i| car(i * 16, 6.0, 4.5, 4.0, 0.0, 0.0)).collect();
        assert!(run(&s).iter().all(|&m| m == (0.0, 0.0)), "{:?}", run(&s));
    }

    #[test]
    fn an_impact_pulses_both_and_fades() {
        let mut s: Vec<_> = (0..5).map(|i| car(i * 16, 25.0, 25.0, 0.0, 0.0, 0.0)).collect();
        s.push(car(80, 5.0, 5.0, 0.0, 0.0, 0.0));
        s.push(car(400, 5.0, 5.0, 0.0, 0.0, 0.0));
        let out = run(&s);
        let hit = out[5];
        assert!(hit.0 > 0.5 && hit.1 > 0.5, "{hit:?}");
        assert_eq!(out[6], (0.0, 0.0), "faded after 250 ms");
    }

    #[test]
    fn launch_shift_damage_and_landing_reach_the_right_trigger() {
        let launch: Vec<_> =
            (0..30).map(|i| car(i * 16, 1.2 + i as f32 * 0.1, 1.2 + i as f32 * 0.1, 0.0, 1.0, 0.0)).collect();
        assert!(peak(&launch).1 > 0.0, "launch");
        let shift: Vec<_> =
            (0..6).map(|i| car(i * 16, 11.0 + i as f32 * 0.4, 11.0 + i as f32 * 0.4, 0.0, 0.5, 0.0)).collect();
        assert!(peak(&shift).1 > 0.0, "upshift");
        let damage: Vec<_> =
            (0..30).map(|i| Sample { engine_health: 0.1, ..car(i * 16, 10.0, 10.0, 0.0, 0.5, 0.0) }).collect();
        assert!(peak(&damage).1 > 0.0, "damaged engine");
        let mut landing: Vec<_> = (0..5).map(|i| car_in_air(i * 16, 20.0, -12.0)).collect();
        landing.push(car(80, 20.0, 20.0, 0.0, 0.0, 0.0));
        let p = peak(&landing);
        assert!(p.0 > 0.0 && p.1 > 0.0, "landing {p:?}");
    }

    #[test]
    fn gain_zero_silences_and_weak_levels_are_cut() {
        let c = Config { gain: 0.0, ..Config::with_gain(1.0) };
        assert_eq!(shape(0.5, &c), 0.0);
        let c = Config::with_gain(1.0);
        assert_eq!(shape(0.01, &c), 0.0);
        assert_eq!(shape(0.03, &c), 0.08, "raised to the floor");
        assert_eq!(shape(2.0, &c), 1.0);
    }
}
