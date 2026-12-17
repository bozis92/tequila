//! The title's script update, for features that call its script functions
//! (build 1.0.2.1 only, Windows only): the vehicle feedback of the Xbox
//! impulse triggers (`crate::impulse`).
//!
//! An entry hook on the script update (`0x144f677a0`) takes its return; when
//! it returns, on the title's script thread, each feature's tick runs. A
//! script function is called by its RVA in 1.0.2.1 after the hash its
//! argument-count guard names was checked ([`check`]).
//!
//! Ported (fork, 14/12/2026) from Darner (`crates/darner-hle/src/scripthook.rs`,
//! github.com/tyr0nsur/Darner, commit 14db8b50, GPL-3.0-or-later), which took
//! the call context layout and the way handlers are recognised from
//! ImpulseTriggersVI by okone1995 (github.com/okone1995/ImpulseTriggersVI,
//! commit 5256d9d, GPL-3.0), adapted there from gta6master (MIT, Copyright (c)
//! 2026 gta6master contributors). Changes here: our `larp_loader::callhook`,
//! the image size passed in, and only the impulse tick (no trainer).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use larp_loader::callhook::{self, Regs};

/// The first 16 hex digits of build 1.0.2.1's BLAKE3 hash.
pub(crate) const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// The script update (`rcx` = the thread collection), and its first
/// instructions: `push r15; push r14; push rsi; push rdi; push rbp; push rbx;
/// sub rsp, 0x28`.
const UPDATE_ALL: usize = 0x4f6_77a0;
const UPDATE_ALL_PROLOGUE: [u8; 12] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28,
];

/// A script function: its RVA in 1.0.2.1 and the hash it is known by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Native {
    pub rva: usize,
    pub hash: u64,
}

static BASE: AtomicUsize = AtomicUsize::new(0);
static SIZE: AtomicUsize = AtomicUsize::new(0);
static AFTER: AtomicUsize = AtomicUsize::new(0);
static HOOKED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Return addresses of the script updates being run on this thread.
    static RETURNS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Whether the script update is hooked (its ticks run).
pub(crate) fn hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Hooks the script update of build 1.0.2.1; another build is left alone.
/// Only done when a feature needs it ([`crate::impulse::wants_vehicle`]).
///
/// # Safety
/// `base` is the mapped title image of `size` bytes and no title thread runs
/// yet.
pub unsafe fn install(blake3_hex: &str, base: usize, size: usize) {
    if !cfg!(windows) || hooked() {
        return;
    }
    if !crate::impulse::wants_vehicle() {
        return;
    }
    if !blake3_hex.to_ascii_lowercase().starts_with(BUILD_1_0_2_1) {
        tracing::info!("script update (fork): not hooked (the script functions are known for build 1.0.2.1)");
        return;
    }
    let stub = match callhook::after_stub(updated) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "script update (fork): not hooked (after_stub failed)");
            return;
        }
    };
    AFTER.store(stub, Ordering::Relaxed);
    SIZE.store(size, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller's promise; the prologue is checked before it is replaced.
    match unsafe { callhook::hook_entry(base + UPDATE_ALL, &UPDATE_ALL_PROLOGUE, updating) } {
        Ok(()) => {
            HOOKED.store(true, Ordering::Release);
            tracing::info!("script update (fork): hooked");
        }
        Err(e) => tracing::warn!(error = %e, "script update (fork): not hooked"),
    }
}

/// Whether each function is where 1.0.2.1 has it: its handler's
/// argument-count guard names the hash it is known by.
pub(crate) fn check(natives: &[Native]) -> bool {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !hooked() {
        return false;
    }
    let size = SIZE.load(Ordering::Relaxed);
    natives.iter().all(|n| {
        // SAFETY: inside the mapped image (bounds checked in `stub_hash`).
        let found = unsafe { stub_hash(base, size, base + n.rva) };
        if found != Some(n.hash) {
            tracing::warn!(
                rva = format_args!("{:#x}", n.rva),
                hash = format_args!("{:#x}", n.hash),
                "script update (fork): script function not where 1.0.2.1 has it"
            );
        }
        found == Some(n.hash)
    })
}

/// The hash a handler's guard branch loads (`cmp dword [rcx+0x10], 0` then a
/// `js` to a block with `mov r64, imm64`), or `None`.
///
/// # Safety
/// `[base, base + size)` is readable.
pub(crate) unsafe fn stub_hash(base: usize, size: usize, at: usize) -> Option<u64> {
    let end = base + size;
    let read = |from: usize, len: usize| -> Option<&[u8]> {
        (from >= base && from.checked_add(len)? <= end)
            .then(|| unsafe { std::slice::from_raw_parts(from as *const u8, len) })
    };
    let code = read(at, 64)?;
    let guard = (0..code.len() - 10).find(|&i| code[i..i + 4] == [0x83, 0x79, 0x10, 0x00])?;
    let mut target = None;
    for j in guard + 4..(guard + 16).min(code.len() - 1) {
        if code[j] == 0x78 {
            target = Some((at + j + 2).wrapping_add_signed(isize::from(code[j + 1] as i8)));
            break;
        }
        if j + 6 <= code.len() && code[j] == 0x0f && code[j + 1] == 0x88 {
            let rel = i32::from_le_bytes([code[j + 2], code[j + 3], code[j + 4], code[j + 5]]);
            target = Some((at + j + 6).wrapping_add_signed(rel as isize));
            break;
        }
    }
    let branch = read(target?, 26)?;
    (0..16)
        .find(|&j| branch[j] == 0x48 && (0xb8..=0xbf).contains(&branch[j + 1]))
        .map(|j| u64::from_le_bytes(branch[j + 2..j + 10].try_into().unwrap()))
        .filter(|&h| h != 0)
}

unsafe extern "C" fn updating(regs: *mut Regs) {
    // SAFETY: the thunk's saved registers.
    let regs = unsafe { &mut *regs };
    RETURNS.with(|r| r.borrow_mut().push(regs.ret));
    regs.ret = AFTER.load(Ordering::Relaxed) as u64;
}

unsafe extern "C" fn updated(_rax: u64, slot: *mut u64) {
    let Some(ret) = RETURNS.with(|r| r.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: the stub's return-address slot.
    unsafe { *slot = ret };
    let _ = std::panic::catch_unwind(crate::impulse::tick);
}

/// The call context a script function's handler takes.
#[repr(C, align(16))]
struct Context {
    args_at: *mut u64,
    ret_at: *mut u64,
    count: i32,
    reserved: u32,
    _pad: u64,
    args: [u64; 32],
    ret: [u64; 4],
}

const _: () = {
    assert!(std::mem::offset_of!(Context, count) == 0x10);
    assert!(std::mem::offset_of!(Context, args) == 0x20);
    assert!(std::mem::offset_of!(Context, ret) == 0x120);
};

/// Calls a script function's handler with `args`, returning its result words.
///
/// # Safety
/// On the script thread, after its update; `native` passed [`check`].
pub(crate) unsafe fn call(native: Native, args: &[u64]) -> [u64; 4] {
    let mut c = Context {
        args_at: std::ptr::null_mut(),
        ret_at: std::ptr::null_mut(),
        count: args.len().min(32) as i32,
        reserved: 0,
        _pad: 0,
        args: [0; 32],
        ret: [0; 4],
    };
    let n = args.len().min(32);
    c.args[..n].copy_from_slice(&args[..n]);
    c.args_at = c.args.as_mut_ptr();
    c.ret_at = c.ret.as_mut_ptr();
    // SAFETY: the caller's promise (a checked handler in the image).
    let handler: extern "system" fn(*mut Context) =
        unsafe { std::mem::transmute(BASE.load(Ordering::Acquire) + native.rva) };
    handler(&mut c);
    c.ret
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_stub_names_its_hash() {
        let mut code = vec![0x83, 0x79, 0x10, 0x00, 0x78, 0x02, 0xc3, 0xc3, 0x48, 0xb8];
        code.extend(0x1122_3344_5566_7788u64.to_le_bytes());
        code.resize(128, 0xcc);
        let base = code.as_ptr() as usize;
        assert_eq!(unsafe { stub_hash(base, code.len(), base) }, Some(0x1122_3344_5566_7788));
        let other = vec![0xc3u8; 128];
        let b = other.as_ptr() as usize;
        assert_eq!(unsafe { stub_hash(b, other.len(), b) }, None);
    }
}
