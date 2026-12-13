//! A game context for the core's own calls into the game, outside of the moments the game
//! hands us one (inventory hooks). Inventory and entity functions take a context built
//! from world-level storages. Without players, the game builds one only once:
//! `FUN_14019c480`, a world system that runs after the world has loaded, fills its context
//! with `FUN_14003aba0` (init) + `FUN_1401b2bf0(ctx, descriptor)` (build). We copy that
//! descriptor; [`with`] builds a context from it and reuses it within an active [`scope`].
//! Must be used on the game thread (hooks of game systems, the network update).

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use chestsort_common::log;
use retour::GenericDetour;

use crate::game::Ctx;
use crate::hooks;

/// Descriptor bytes read by the context builder (last field at +0xe8).
const DESCRIPTOR: usize = 0xf0;
/// Bytes of the world system's stack-held world view kept (pointer, count, inline items).
const WORLD_VIEW: usize = 0x200;
/// The builder writes up to +0x71a8; the game keeps contexts in ~0x71d8 bytes of stack.
const CTX_BYTES: usize = 0x8000;

type SystemFn = unsafe extern "system" fn(system: *mut u8);
type BuildCtxFn = unsafe extern "system" fn(ctx: *mut u8, descriptor: *const u8);
type InitCtxFn = unsafe extern "system" fn(ctx: *mut u8);

struct Hooks {
    boot: GenericDetour<SystemFn>,
    build: GenericDetour<BuildCtxFn>,
    init: InitCtxFn,
}
unsafe impl Send for Hooks {}
unsafe impl Sync for Hooks {}

static HOOKS: OnceLock<Hooks> = OnceLock::new();
static IN_BOOT: AtomicBool = AtomicBool::new(false);
static DESCRIPTOR_COPY: OnceLock<[u8; DESCRIPTOR]> = OnceLock::new();
/// Called once on the game thread when the world has loaded and contexts can be built.
static ON_READY: Mutex<Vec<fn()>> = Mutex::new(Vec::new());

pub fn install() -> Result<(), String> {
    unsafe {
        let boot = GenericDetour::<SystemFn>::new(std::mem::transmute::<usize, SystemFn>(hooks::address("boot_system")?), boot_hook).map_err(|e| e.to_string())?;
        let build = GenericDetour::<BuildCtxFn>::new(std::mem::transmute::<usize, BuildCtxFn>(hooks::address("build_ctx")?), build_hook).map_err(|e| e.to_string())?;
        let init = std::mem::transmute::<usize, InitCtxFn>(hooks::address("init_ctx")?);
        let hooks = HOOKS.get_or_init(|| Hooks { boot, build, init });
        hooks.boot.enable().map_err(|e| e.to_string())?;
        hooks.build.enable().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Runs `f` once the world has loaded (immediately if it has).
pub fn on_ready(f: fn()) {
    if ready() {
        f();
    } else {
        ON_READY.lock().unwrap().push(f);
    }
}

pub fn ready() -> bool {
    DESCRIPTOR_COPY.get().is_some()
}

unsafe extern "system" fn build_hook(ctx: *mut u8, descriptor: *const u8) {
    if IN_BOOT.load(Ordering::Relaxed) {
        DESCRIPTOR_COPY.get_or_init(|| {
            let mut bytes = [0u8; DESCRIPTOR];
            std::ptr::copy_nonoverlapping(descriptor, bytes.as_mut_ptr(), DESCRIPTOR);
            // The first field points at a small object on the world system's stack (the
            // world view: a pointer into itself, a count, then heap pointers), valid only
            // while that system runs. Keep a heap copy with its self-references moved along.
            let view = *(descriptor.add(8) as *const usize);
            let mut stable = vec![0usize; WORLD_VIEW / 8].into_boxed_slice();
            std::ptr::copy_nonoverlapping(view as *const usize, stable.as_mut_ptr(), stable.len());
            let stable = Box::leak(stable);
            let copy_base = stable.as_ptr() as usize;
            for word in stable.iter_mut() {
                if *word >= view && *word < view + WORLD_VIEW {
                    *word = *word - view + copy_base;
                }
            }
            bytes[8..16].copy_from_slice(&copy_base.to_le_bytes());
            bytes
        });
    }
    HOOKS.get().unwrap().build.call(ctx, descriptor)
}

unsafe extern "system" fn boot_hook(system: *mut u8) {
    let hooks = HOOKS.get().unwrap();
    let first = !ready();
    IN_BOOT.store(true, Ordering::Relaxed);
    hooks.boot.call(system);
    IN_BOOT.store(false, Ordering::Relaxed);
    if first && ready() {
        log!("world context ready");
        let callbacks = std::mem::take(&mut *ON_READY.lock().unwrap());
        for f in callbacks {
            f();
        }
    }
}

struct CtxSlot {
    /// Lazily heap-allocated 16-byte-aligned buffer reused across calls on this thread.
    memory: Option<Box<[u128]>>,
    depth: u32,
    built: bool,
}

impl CtxSlot {
    const fn new() -> Self {
        Self { memory: None, depth: 0, built: false }
    }
}

thread_local! {
    static CTX: RefCell<CtxSlot> = const { RefCell::new(CtxSlot::new()) };
}

/// Keeps a thread-local game context alive across calls in a synchronous frame or callback.
/// Built lazily on the first [`with`] call and invalidated when the outermost guard drops.
pub struct ScopeGuard {
    _not_send: PhantomData<*mut ()>,
}

/// Opens a frame-local context scope on the current thread; nested scopes share one context
/// until the outermost guard drops.
#[must_use]
pub fn scope() -> ScopeGuard {
    CTX.with(|cell| {
        cell.borrow_mut().depth += 1;
    });
    ScopeGuard { _not_send: PhantomData }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        CTX.with(|cell| {
            let mut slot = cell.borrow_mut();
            slot.depth = slot.depth.saturating_sub(1);
            if slot.depth == 0 {
                slot.built = false;
            }
        });
    }
}

/// Lazily allocates this thread's 32 KiB context buffer once and builds it if the active scope
/// has not built one yet, returning the pointer after releasing the `RefCell` borrow.
fn maybe_build(build: impl FnOnce(*mut u8)) -> *mut Ctx {
    CTX.with(|cell| {
        let slot = &mut *cell.borrow_mut();
        let memory = slot.memory.get_or_insert_with(|| vec![0u128; CTX_BYTES / 16].into_boxed_slice());
        let ptr = memory.as_mut_ptr() as *mut u8;
        if !slot.built {
            memory.fill(0);
            build(ptr);
            slot.built = true;
        }
        ptr as *mut Ctx
    })
}

/// Runs `f` with a game context, or `None` before the world has loaded.
///
/// Reuses an existing context built in the current [`scope`], or builds a new context for
/// the scope if none has been built yet. If called outside of a [`scope`], it always builds
/// a new context. Contexts are always built in the same thread-local memory region.
pub fn with<R>(f: impl FnOnce(*mut Ctx) -> R) -> Option<R> {
    let descriptor = DESCRIPTOR_COPY.get()?;
    let hooks = HOOKS.get()?;
    let _guard = scope();
    let ctx = maybe_build(|ctx| unsafe {
        (hooks.init)(ctx);
        hooks.build.call(ctx, descriptor.as_ptr());
    });
    // `maybe_build` drops the `RefCell` borrow before returning, so re-entrant `with` calls share `ctx`.
    Some(f(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot_state() -> (u32, bool, usize) {
        CTX.with(|cell| {
            let slot = cell.borrow();
            let ptr = slot.memory.as_ref().map_or(0, |m| m.as_ptr() as usize);
            (slot.depth, slot.built, ptr)
        })
    }

    fn with_test<R>(build: impl FnOnce(*mut u8), f: impl FnOnce(*mut Ctx) -> R) -> R {
        let _guard = scope();
        f(maybe_build(build))
    }

    #[test]
    fn lazy_scope_does_not_build_without_with_call() {
        assert_eq!(slot_state().0, 0);
        assert!(!slot_state().1);
        {
            let _guard = scope();
            assert_eq!(slot_state().0, 1);
            assert!(!slot_state().1);
        }
        assert_eq!(slot_state().0, 0);
        assert!(!slot_state().1);
    }

    #[test]
    fn frame_reuse_builds_once_and_reuses_pointer() {
        let _guard = scope();
        let mut builds = 0usize;
        let p1 = with_test(
            |ptr| {
                builds += 1;
                unsafe { *ptr = 0xAA };
            },
            |ctx| ctx as usize,
        );
        let p2 = with_test(
            |_| {
                builds += 1;
            },
            |ctx| unsafe {
                assert_eq!(*(ctx as *const u8), 0xAA);
                ctx as usize
            },
        );
        assert_eq!(builds, 1);
        assert_eq!(p1, p2);
    }

    #[test]
    fn cross_scope_reset_zeroes_and_rebuilds_in_same_buffer() {
        let p1 = {
            let _guard = scope();
            with_test(
                |ptr| unsafe { *ptr = 0x55 },
                |ctx| {
                    unsafe { *(ctx as *mut u8).add(64) = 0x99 };
                    ctx as usize
                },
            )
        };
        assert_eq!(slot_state().0, 0);
        assert!(!slot_state().1);

        let _guard = scope();
        let mut builds = 0usize;
        let p2 = with_test(
            |ptr| {
                builds += 1;
                unsafe {
                    assert_eq!(*ptr, 0);
                    assert_eq!(*ptr.add(64), 0);
                    *ptr = 0x77;
                }
            },
            |ctx| ctx as usize,
        );
        assert_eq!(builds, 1);
        assert_eq!(p1, p2);
    }

    #[test]
    fn nested_scope_and_reentrant_with_share_context() {
        let outer = scope();
        let builds = std::cell::Cell::new(0usize);
        let (p_outer, p_inner) = with_test(
            |ptr| {
                builds.set(builds.get() + 1);
                unsafe { *ptr = 0x11 };
            },
            |ctx_outer| {
                let inner_guard = scope();
                let p_in = with_test(
                    |_| {
                        builds.set(builds.get() + 1);
                    },
                    |ctx_inner| ctx_inner as usize,
                );
                assert_eq!(slot_state().0, 3);
                assert!(slot_state().1);
                drop(inner_guard);
                assert_eq!(slot_state().0, 2);
                assert!(slot_state().1);
                (ctx_outer as usize, p_in)
            },
        );
        assert_eq!(builds.get(), 1);
        assert_eq!(p_outer, p_inner);
        assert_eq!(slot_state().0, 1);
        assert!(slot_state().1);
        drop(outer);
        assert_eq!(slot_state().0, 0);
        assert!(!slot_state().1);
    }

    #[test]
    fn panic_unwind_resets_scope_and_built_flag() {
        let res = std::panic::catch_unwind(|| {
            let _guard = scope();
            with_test(|ptr| unsafe { *ptr = 0xAB }, |_| panic!("boom"));
        });
        assert!(res.is_err());
        assert_eq!(slot_state().0, 0);
        assert!(!slot_state().1);

        let mut builds = 0usize;
        with_test(
            |ptr| {
                builds += 1;
                unsafe { assert_eq!(*ptr, 0) };
            },
            |_| {},
        );
        assert_eq!(builds, 1);
        assert_eq!(slot_state().0, 0);
        assert!(!slot_state().1);
    }

    #[test]
    fn unscoped_calls_rebuild_every_time_using_same_buffer() {
        let mut builds = 0usize;
        let p1 = with_test(
            |ptr| {
                builds += 1;
                unsafe { *ptr = 0x01 };
            },
            |ctx| {
                unsafe { *(ctx as *mut u8).add(16) = 0xEE };
                ctx as usize
            },
        );
        let p2 = with_test(
            |ptr| {
                builds += 1;
                unsafe {
                    assert_eq!(*ptr, 0);
                    assert_eq!(*ptr.add(16), 0);
                }
            },
            |ctx| ctx as usize,
        );
        assert_eq!(builds, 2);
        assert_eq!(p1, p2);
        assert_eq!(slot_state().0, 0);
        assert!(!slot_state().1);
    }

    #[test]
    fn thread_local_slots_are_isolated() {
        let _guard = scope();
        let main_ptr = with_test(|_| {}, |ctx| ctx as usize);
        let (other_depth, other_built, other_ptr) = std::thread::spawn(|| {
            let before = slot_state();
            let ptr = with_test(|_| {}, |ctx| ctx as usize);
            (before.0, before.1, ptr)
        })
        .join()
        .unwrap();
        assert_eq!(other_depth, 0);
        assert!(!other_built);
        assert_ne!(main_ptr, other_ptr);
        assert_eq!(slot_state().0, 1);
        assert!(slot_state().1);
    }
}
