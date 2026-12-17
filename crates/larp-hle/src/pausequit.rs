//! Leave the game from its pause menu with the pad (fork, 15/12/2026; build
//! 1.0.2.1 only): while the title's pause menu shows, a line at the top of
//! the screen says so, and L3 + R3 held together for 1.5 s ends the title the
//! way closing its window does (it suspends first, so the last autosave
//! stands). Nothing else changes outside the pause menu. `LARP_PAUSE_QUIT=0`
//! turns it off.
//!
//! The pause menu is the title's pause flags or its pause menu's HUD
//! component, read as `crate::mouselook` reads them, on the input thread.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use larp_gpu::overlay::{self, Band, Panel, Row, Span, Tone};

/// How long L3 + R3 are held to leave.
const HOLD: Duration = Duration::from_millis(1500);
/// How often the pause menu is looked for.
const CHECK: Duration = Duration::from_millis(100);

static BASE: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hint {
    None,
    Ask,
    Leaving,
}

struct State {
    checked: Option<Instant>,
    paused: bool,
    held_since: Option<Instant>,
    hint: Hint,
    quit: bool,
}

static STATE: Mutex<State> =
    Mutex::new(State { checked: None, paused: false, held_since: None, hint: Hint::None, quit: false });

fn wanted() -> bool {
    !std::env::var("LARP_PAUSE_QUIT")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Turns it on for the image of build 1.0.2.1 at `base`; call before the
/// title runs.
pub fn install(blake3_hex: &str, base: usize) {
    if !wanted() {
        tracing::info!("pause quit (fork): off (LARP_PAUSE_QUIT=0)");
        return;
    }
    if blake3_hex != crate::mouselook::BUILD {
        tracing::info!("pause quit (fork): off (the pause menu is known for build 1.0.2.1)");
        return;
    }
    BASE.store(base, Ordering::Release);
    tracing::info!("pause quit (fork): L3 + R3 held 1.5 s in the pause menu leaves the game (LARP_PAUSE_QUIT)");
}

fn panel(hint: Hint) -> Panel {
    let text = match hint {
        Hint::Leaving => "Saindo do jogo...",
        _ => "Segure L3 + R3 para sair do jogo",
    };
    let columns = text.len() as u16 + 4;
    Panel {
        columns,
        rows: vec![Row {
            band: Band::Title,
            spans: vec![Span { column: 2, text: text.to_string(), tone: Tone::Heading }],
        }],
    }
}

fn show(state: &mut State, hint: Hint) {
    if state.hint == hint && (hint == Hint::None || overlay::hint_shown()) {
        return;
    }
    if hint == Hint::None {
        overlay::hide_hint();
    } else {
        overlay::show_hint(panel(hint));
    }
    state.hint = hint;
}

/// Each input poll: the joined pad's buttons, and the bits of L3 and R3.
pub(crate) fn poll(buttons: u32, sticks: u32) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.quit {
        return;
    }
    let now = Instant::now();
    if state.checked.is_none_or(|t| now.duration_since(t) >= CHECK) {
        state.checked = Some(now);
        // SAFETY: `BASE` is set only for the image of build 1.0.2.1.
        state.paused = unsafe { crate::mouselook::pause_menu_at(base) };
    }
    if !state.paused {
        state.held_since = None;
        show(&mut state, Hint::None);
        return;
    }
    if buttons & sticks == sticks {
        let since = *state.held_since.get_or_insert(now);
        if now.duration_since(since) >= HOLD {
            state.quit = true;
            show(&mut state, Hint::Leaving);
            drop(state);
            tracing::info!("pause quit (fork): L3 + R3 held in the pause menu");
            crate::modules::lifecycle::end_title("quit from the pause menu (fork)", Box::new(|| {}));
            return;
        }
    } else {
        state.held_since = None;
    }
    show(&mut state, Hint::Ask);
}
