//! macOS keyboard listener using CGEventTap

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventSource, CGEventSourceStateID,
    CGEventTapCallBack, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType,
};

use crate::error::{Error, Result};
use crate::platform::state::{BlockingHotkeys, ListenerState};
use crate::types::{Key, KeyEvent, Modifiers};

use super::keycode::{flags_have_alpha_shift, flags_have_fn, keycode_to_key, keycode_to_modifier};
use super::permissions::check_accessibility;

/// The tap thread's run loop, handed back to the public listener so Drop can
/// stop it. CFRunLoop is one of the documented thread-safe CF types; objc2
/// doesn't mark it Send, hence the wrapper.
pub(crate) struct TapRunLoop(CFRetained<CFRunLoop>);

unsafe impl Send for TapRunLoop {}

impl TapRunLoop {
    /// Stop the tap thread's run loop. Callable from any thread.
    ///
    /// A bare CFRunLoopStop only affects a loop that is currently between
    /// entry and exit — the stop flag lives in per-run data that is reset on
    /// every entry — so a stop landing in the gap between the `running`
    /// check and CFRunLoopRun entering would be silently lost and the tap
    /// thread would park forever. Enqueue the stop as a run-loop block
    /// instead: the block queue persists across entries, so the request
    /// executes either right away (after the wake-up) or at the next entry.
    /// Both behaviors verified empirically on macOS 26.5: a pre-entry
    /// CFRunLoopStop is a no-op, a pre-entry enqueued block stops the loop
    /// the moment it is entered.
    pub(crate) fn stop(&self) {
        let block = block2::StackBlock::new(|| {
            if let Some(rl) = CFRunLoop::current() {
                rl.stop();
            }
        });
        unsafe {
            self.0.perform_block(
                objc2_core_foundation::kCFRunLoopCommonModes.map(|m| m.as_ref()),
                Some(&block),
            );
        }
        self.0.wake_up();
    }
}

/// Internal listener state returned to KeyboardListener
pub(crate) struct MacOSListenerState {
    pub event_receiver: Receiver<KeyEvent>,
    pub thread_handle: Option<JoinHandle<()>>,
    pub running: Arc<AtomicBool>,
    pub blocking_hotkeys: Option<BlockingHotkeys>,
    pub run_loop: TapRunLoop,
}

/// Spawn a macOS keyboard listener using CGEventTap
pub(crate) fn spawn(blocking_hotkeys: Option<BlockingHotkeys>) -> Result<MacOSListenerState> {
    if !check_accessibility() {
        return Err(Error::AccessibilityNotGranted);
    }

    let (tx, rx) = mpsc::channel();
    let state = Arc::new(Mutex::new(ListenerState::new(tx, blocking_hotkeys.clone())));
    let running = Arc::new(AtomicBool::new(true));

    // Channel reporting event tap creation: the tap thread's run loop on
    // success (needed to stop it later), or an error message.
    let (init_tx, init_rx) = mpsc::channel::<std::result::Result<TapRunLoop, String>>();

    let thread_state = Arc::clone(&state);
    let thread_running = Arc::clone(&running);

    let handle = thread::spawn(move || {
        run_event_tap(thread_state, thread_running, may_run_active_tap, init_tx);
    });

    // Wait for the event tap to be created
    let run_loop = match init_rx.recv() {
        Ok(Ok(run_loop)) => run_loop,
        Ok(Err(msg)) => {
            return Err(Error::EventTapCreationFailed(msg));
        }
        Err(_) => {
            return Err(Error::EventTapCreationFailed(
                "Event tap thread terminated unexpectedly".to_string(),
            ));
        }
    };

    Ok(MacOSListenerState {
        event_receiver: rx,
        thread_handle: Some(handle),
        running,
        blocking_hotkeys,
        run_loop,
    })
}

/// Reconcile internally tracked modifiers against the actual CGEventFlags from the OS.
///
/// This corrects drift caused by missed events (e.g., tap disabled by timeout, system
/// interruptions like Mission Control or screen lock). Should only be called for
/// non-FlagsChanged events, where flags reflect the current state with no change pending.
fn reconcile_modifiers(current: &mut Modifiers, flags: CGEventFlags) {
    // If OS says a modifier group is NOT held, clear our tracked bits.
    // This fixes "stuck modifier" from missed release events.
    if !flags.contains(CGEventFlags::MaskControl) {
        current.remove(Modifiers::CTRL_LEFT | Modifiers::CTRL_RIGHT);
    }
    if !flags.contains(CGEventFlags::MaskShift) {
        current.remove(Modifiers::SHIFT_LEFT | Modifiers::SHIFT_RIGHT);
    }
    if !flags.contains(CGEventFlags::MaskCommand) {
        current.remove(Modifiers::CMD_LEFT | Modifiers::CMD_RIGHT);
    }
    if !flags.contains(CGEventFlags::MaskAlternate) {
        current.remove(Modifiers::OPT_LEFT | Modifiers::OPT_RIGHT);
    }

    // If OS says a modifier group IS held but we have no bits for it,
    // we missed a press event. Default to left side as fallback.
    if flags.contains(CGEventFlags::MaskControl) && !current.intersects(Modifiers::CTRL) {
        current.insert(Modifiers::CTRL_LEFT);
    }
    if flags.contains(CGEventFlags::MaskShift) && !current.intersects(Modifiers::SHIFT) {
        current.insert(Modifiers::SHIFT_LEFT);
    }
    if flags.contains(CGEventFlags::MaskCommand) && !current.intersects(Modifiers::CMD) {
        current.insert(Modifiers::CMD_LEFT);
    }
    if flags.contains(CGEventFlags::MaskAlternate) && !current.intersects(Modifiers::OPT) {
        current.insert(Modifiers::OPT_LEFT);
    }
}

/// Which part of a key press a KeyDown/KeyUp event is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PressPhase {
    /// The initial key-down.
    Down,
    /// An autorepeat key-down.
    Repeat,
    /// The key-up.
    Up,
}

/// Blocking decisions per key press. A key-down blocked as a hotkey keeps its
/// autorepeats and key-up blocked, whatever the modifiers are by then. A
/// key-up always follows its key-down's decision.
///
/// The repeats of a press whose key-down passed are still judged on their own
/// modifiers: pressing Space just before Opt and holding fires Opt+Space from
/// the repeats, and those repeats must not also type into the app.
///
/// Judging every event on its own modifiers splits a press between us and the
/// focused app as soon as the modifiers change mid-press: releasing Cmd before
/// Space leaked an orphan Space key-up, and a modifier dropped while the key
/// was held let its autorepeats through, typing spaces while the hotkey was
/// still pressed (cjpais/Handy#2228). The reverse also happened: a press that
/// passed could have its key-up blocked, leaving the key stuck down in the app.
///
/// A press whose key-down we never saw (the listener started mid-press, or the
/// tap was disabled) has no decision; its events are judged on their own
/// modifiers, exactly as before.
#[derive(Debug, Default)]
struct PressBlocking {
    /// Keycode of each press in progress -> whether it is blocked.
    decided: HashMap<u16, bool>,
}

impl PressBlocking {
    /// Whether to block this event. `matches_hotkey`: whether the event, judged
    /// on its own modifiers, matches a blocking hotkey.
    fn decide(&mut self, keycode: u16, phase: PressPhase, matches_hotkey: bool) -> bool {
        match phase {
            PressPhase::Down => {
                // A fresh press always decides anew, which also replaces a
                // stale decision left by a key-up we missed.
                self.decided.insert(keycode, matches_hotkey);
                matches_hotkey
            }
            // A blocked press stays blocked. The repeats of a press that
            // passed (or that we never saw) are judged on their own, as
            // before: the manager fires the hotkey on a matching repeat, so
            // letting it through would reach the app as well.
            PressPhase::Repeat => self.decided.get(&keycode) == Some(&true) || matches_hotkey,
            PressPhase::Up => self.decided.remove(&keycode).unwrap_or(matches_hotkey),
        }
    }

    /// Forget every press in progress. Used when the tap was disabled: key
    /// events may have been missed, so recorded decisions can be stale.
    fn forget_all(&mut self) {
        self.decided.clear();
    }
}

/// Whether an event was posted by this process (e.g. text typed or pasted
/// with enigo by the app that owns this listener).
fn posted_by_this_process(event: &CGEvent) -> bool {
    CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUnixProcessID)
        == i64::from(std::process::id())
}

/// Context handed to the event tap callback through the refcon pointer.
///
/// `tap` is filled in right after `CGEventTapCreate` returns. The callback and
/// `run_event_tap` execute on the same thread (callbacks only fire while that
/// thread runs its run loop), so a plain `Cell`/`RefCell` is sound.
struct CallbackCtx {
    state: Arc<Mutex<ListenerState>>,
    tap: Cell<Option<NonNull<CFMachPort>>>,
    presses: RefCell<PressBlocking>,
    /// We switched the tap off because the accessibility permission is gone.
    paused: Cell<bool>,
    /// Counts the pauses, so a recheck chain left from an earlier pause stops.
    pause_epoch: Cell<u64>,
    /// The permission check (`may_run_active_tap`); replaced in tests.
    is_trusted: fn() -> bool,
}

impl CallbackCtx {
    fn new(state: Arc<Mutex<ListenerState>>, is_trusted: fn() -> bool) -> Self {
        CallbackCtx {
            state,
            tap: Cell::new(None),
            presses: RefCell::new(PressBlocking::default()),
            paused: Cell::new(false),
            pause_epoch: Cell::new(0),
            is_trusted,
        }
    }

    /// Keep the tap on only while we have the accessibility permission.
    ///
    /// Once the permission is revoked, an enabled tap gets no events, but
    /// every keyboard and mouse event of the session still waits on it: the
    /// whole Mac stops responding (cjpais/Handy#1281). A disabled tap is out
    /// of the input path, and goes back on when the permission returns.
    fn check_access(&self) {
        let trusted = (self.is_trusted)();
        if !trusted && self.paused.get() {
            // Already off. Our own disable comes back as a
            // TapDisabledByUserInput pseudo-event, which lands here again.
            return;
        }
        if let Some(tap) = self.tap.get() {
            // Safety: the tap outlives the context (see run_event_tap).
            CGEvent::tap_enable(unsafe { tap.as_ref() }, trusted);
        }
        let was_paused = self.paused.replace(!trusted);
        // Log only the transitions: the check also runs on every tccd
        // notification, which fires for any app's permission change.
        if !trusted {
            log::warn!("accessibility permission revoked; event tap paused");
            let epoch = self.pause_epoch.get().wrapping_add(1);
            self.pause_epoch.set(epoch);
            self.schedule_paused_recheck(epoch, 0);
        } else if was_paused {
            log::info!("accessibility permission granted; event tap resumed");
            self.resync_after_gap();
        }
    }

    /// While paused, check the permission again on a backoff, in case no tccd
    /// notification comes when it returns (or a check said "revoked" by
    /// mistake): without this the hotkeys would stay off until a restart.
    /// Only runs while paused, so an enabled tap sees no extra checks.
    fn schedule_paused_recheck(&self, epoch: u64, attempt: usize) {
        let Some(run_loop) = CFRunLoop::current() else {
            return;
        };
        let run_loop = TapRunLoop(run_loop);
        let delay = PAUSED_RECHECK_DELAYS_SECS[attempt.min(PAUSED_RECHECK_DELAYS_SECS.len() - 1)];
        let recheck = block2::RcBlock::new(move || {
            run_loop.on_tap_thread(move |ctx| ctx.recheck_while_paused(epoch, attempt));
        });
        unsafe {
            dispatch_after(
                dispatch_time(0, delay * 1_000_000_000),
                dispatch_get_global_queue(0, 0),
                &recheck,
            );
        }
    }

    fn recheck_while_paused(&self, epoch: u64, attempt: usize) {
        let current = || self.paused.get() && self.pause_epoch.get() == epoch;
        if !current() {
            return;
        }
        self.check_access();
        if current() {
            self.schedule_paused_recheck(epoch, attempt.saturating_add(1));
        }
    }

    /// The tap was off for a while, so events were missed.
    fn resync_after_gap(&self) {
        // Forget per-press decisions so they cannot apply to a later,
        // unrelated press.
        self.presses.borrow_mut().forget_all();
        if let Ok(mut state) = self.state.lock() {
            reconcile_modifiers(
                &mut state.current_modifiers,
                CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState),
            );
        }
    }
}

/// tccd posts this Darwin notification after a privacy permission changed.
/// It arrives through libdispatch, so it needs no main-thread run loop.
const TCC_ACCESS_CHANGED: &std::ffi::CStr = c"com.apple.tcc.access.changed";

/// Every change is checked a second time this much later, in case
/// WindowServer had not picked it up yet.
const ACCESS_RECHECK_DELAY_NANOS: i64 = 500_000_000;

/// Delays between the permission checks while the tap is paused; the last
/// one repeats until the tap is back on.
const PAUSED_RECHECK_DELAYS_SECS: [i64; 4] = [1, 5, 30, 300];

extern "C" {
    fn notify_register_dispatch(
        name: *const std::ffi::c_char,
        out_token: *mut i32,
        queue: *mut c_void,
        handler: &block2::DynBlock<dyn Fn(i32)>,
    ) -> u32;
    fn notify_cancel(token: i32) -> u32;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after(when: u64, queue: *mut c_void, block: &block2::DynBlock<dyn Fn()>);
}

thread_local! {
    /// The CallbackCtx of the tap running on this thread.
    static TAP_CTX: Cell<*const CallbackCtx> = const { Cell::new(std::ptr::null()) };
}

impl TapRunLoop {
    /// Run `CallbackCtx::check_access` on the tap thread. Callable from any
    /// thread; does nothing once the tap thread has left its run loop.
    fn check_access(&self) {
        self.on_tap_thread(CallbackCtx::check_access);
    }

    /// Run `f` with the tap thread's CallbackCtx, on that thread. Callable
    /// from any thread; does nothing once the tap thread has left its run loop.
    fn on_tap_thread(&self, f: impl Fn(&CallbackCtx) + Clone + 'static) {
        let block = block2::StackBlock::new(move || {
            let ctx = TAP_CTX.with(Cell::get);
            if !ctx.is_null() {
                // Safety: run_event_tap clears TAP_CTX before freeing it.
                f(unsafe { &*ctx });
            }
        });
        unsafe {
            self.0.perform_block(
                objc2_core_foundation::kCFRunLoopCommonModes.map(|m| m.as_ref()),
                Some(&block),
            );
        }
        self.0.wake_up();
    }

    /// The permission may have changed: check now and once more shortly.
    fn on_access_changed(&self) {
        self.check_access();
        let run_loop = TapRunLoop(self.0.clone());
        let recheck = block2::RcBlock::new(move || run_loop.check_access());
        unsafe {
            dispatch_after(
                dispatch_time(0, ACCESS_RECHECK_DELAY_NANOS),
                dispatch_get_global_queue(0, 0),
                &recheck,
            );
        }
    }
}

/// Call `on_access_changed` for this tap thread on every permission change.
/// Returns the token for `notify_cancel`.
fn observe_access_changes(run_loop: &CFRetained<CFRunLoop>) -> Option<i32> {
    let run_loop = TapRunLoop(run_loop.clone());
    let handler = block2::RcBlock::new(move |_token: i32| run_loop.on_access_changed());
    let mut token = 0;
    let status = unsafe {
        notify_register_dispatch(
            TCC_ACCESS_CHANGED.as_ptr(),
            &mut token,
            dispatch_get_global_queue(0, 0),
            &handler,
        )
    };
    (status == 0).then_some(token)
}

/// Whether we have the accessibility permission, asked fresh: creating an
/// active tap makes WindowServer check it. AXIsProcessTrusted() answers from
/// a per-process cache that can keep saying "trusted" after a revoke. The
/// probe tap matches no real event type and is destroyed at once.
fn may_run_active_tap() -> bool {
    unsafe extern "C-unwind" fn pass(
        _proxy: CGEventTapProxy,
        _event_type: CGEventType,
        event: NonNull<CGEvent>,
        _user_info: *mut c_void,
    ) -> *mut CGEvent {
        event.as_ptr()
    }
    let tap = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::TailAppendEventTap,
            CGEventTapOptions::Default,
            1 << CGEventType::Null.0,
            Some(pass),
            std::ptr::null_mut(),
        )
    };
    tap.inspect(|tap| CFMachPort::invalidate(tap)).is_some()
}

/// The callback function for the event tap
///
/// Returns NULL to block the event, or the event pointer to pass it through.
unsafe extern "C-unwind" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    // Safety: user_info is the CallbackCtx owned by run_event_tap
    let ctx = &*(user_info as *const CallbackCtx);

    // Handle tap-disable pseudo-events before touching the state lock: macOS
    // stops delivering real events until the tap is re-enabled, so recovery
    // must not depend on the mutex being healthy. Re-enabling from the
    // callback (rather than polling CGEventTapIsEnabled from the run loop) is
    // the Apple-documented pattern and avoids recurring WindowServer RPCs —
    // those leak kernel IPC vouchers and eventually panic the whole machine
    // (cjpais/Handy#1827).
    if matches!(
        event_type,
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
    ) {
        // Re-enables only while we still have the accessibility permission.
        ctx.check_access();
        ctx.resync_after_gap();
        return event.as_ptr();
    }

    let cg_event = event.as_ref();
    let flags = CGEvent::flags(Some(cg_event));

    let mut should_block = false;

    if let Ok(mut state) = ctx.state.lock() {
        // Reconcile tracked modifiers against OS flags for non-FlagsChanged events.
        // On FlagsChanged, flags reflect the state *after* the current change, so
        // reconciling would fight with the toggle logic.
        let mut event_modifiers = state.current_modifiers;
        if event_type != CGEventType::FlagsChanged {
            reconcile_modifiers(&mut event_modifiers, flags);

            // Our own posted events (e.g. enigo typing with flags forced to
            // zero) don't reflect what the user is holding; storing them would
            // invert the FlagsChanged toggle below. Still report them with
            // their own flags.
            if !posted_by_this_process(cg_event) {
                state.current_modifiers = event_modifiers;
            }
        }

        // Build side-specific modifiers from internally tracked state + FN from flags
        let modifiers = if flags_have_fn(flags) {
            event_modifiers | Modifiers::FN
        } else {
            event_modifiers & !Modifiers::FN
        };

        match event_type {
            CGEventType::KeyDown => {
                let keycode = CGEvent::integer_value_field(
                    Some(cg_event),
                    CGEventField::KeyboardEventKeycode,
                ) as u16;

                let key = keycode_to_key(keycode);

                // Skip keycodes we can't map (e.g. special function keys like
                // Mission Control's 0xA0, or the Globe key's configured action).
                // A key-less KeyEvent carries no usable information, and the
                // Windows/Linux backends already emit mapped keys only.
                if key.is_none() {
                    return event.as_ptr();
                }

                let phase = if CGEvent::integer_value_field(
                    Some(cg_event),
                    CGEventField::KeyboardEventAutorepeat,
                ) != 0
                {
                    PressPhase::Repeat
                } else {
                    PressPhase::Down
                };
                should_block = ctx.presses.borrow_mut().decide(
                    keycode,
                    phase,
                    state.should_block(modifiers, key),
                );

                let _ = state.event_sender.send(KeyEvent {
                    modifiers,
                    key,
                    is_key_down: true,
                    changed_modifier: None,
                });
            }
            CGEventType::KeyUp => {
                let keycode = CGEvent::integer_value_field(
                    Some(cg_event),
                    CGEventField::KeyboardEventKeycode,
                ) as u16;

                let key = keycode_to_key(keycode);

                // Skip unmapped keycodes (same as KeyDown)
                if key.is_none() {
                    return event.as_ptr();
                }

                // Block the key-up iff its key-down was blocked
                should_block = ctx.presses.borrow_mut().decide(
                    keycode,
                    PressPhase::Up,
                    state.should_block(modifiers, key),
                );

                let _ = state.event_sender.send(KeyEvent {
                    modifiers,
                    key,
                    is_key_down: false,
                    changed_modifier: None,
                });
            }
            CGEventType::FlagsChanged => {
                let keycode = CGEvent::integer_value_field(
                    Some(cg_event),
                    CGEventField::KeyboardEventKeycode,
                ) as u16;

                let changed_modifier = keycode_to_modifier(keycode);

                // Check if this is a lock key (e.g., Caps Lock) which comes through
                // as FlagsChanged but isn't a traditional modifier
                let lock_key = keycode_to_key(keycode);

                // Handle lock keys specially - they come through FlagsChanged
                // but don't change our tracked modifier state
                if let Some(key) = lock_key {
                    let is_key_down = flags_have_alpha_shift(flags);

                    should_block = state.should_block(modifiers, Some(key));

                    let _ = state.event_sender.send(KeyEvent {
                        modifiers,
                        key: Some(key),
                        is_key_down,
                        changed_modifier: None,
                    });
                } else if let Some(modifier_bit) = changed_modifier {
                    // The flags can't tell left from right, so side-specific
                    // modifiers toggle their bit. Fn has no sides: read it from
                    // the flags, so a missed Fn event can't invert it for good.
                    let is_key_down = if modifier_bit == Modifiers::FN {
                        flags_have_fn(flags)
                    } else {
                        !state.current_modifiers.contains(modifier_bit)
                    };

                    if is_key_down {
                        state.current_modifiers |= modifier_bit;
                    } else {
                        state.current_modifiers &= !modifier_bit;
                    }

                    // Re-derive modifiers after update (include FN from flags)
                    let new_modifiers = if flags_have_fn(flags) {
                        state.current_modifiers | Modifiers::FN
                    } else {
                        state.current_modifiers & !Modifiers::FN
                    };

                    // Check if this modifier-only combo should be blocked
                    if is_key_down {
                        should_block = state.should_block(new_modifiers, None);
                    }

                    let _ = state.event_sender.send(KeyEvent {
                        modifiers: new_modifiers,
                        key: None,
                        is_key_down,
                        changed_modifier,
                    });
                }
            }
            // Mouse button events
            // Only report left/right clicks when modifiers are held (to avoid noise)
            CGEventType::LeftMouseDown if !modifiers.is_empty() => {
                let _ = state.event_sender.send(KeyEvent {
                    modifiers,
                    key: Some(Key::MouseLeft),
                    is_key_down: true,
                    changed_modifier: None,
                });
            }
            CGEventType::LeftMouseUp if !modifiers.is_empty() => {
                let _ = state.event_sender.send(KeyEvent {
                    modifiers,
                    key: Some(Key::MouseLeft),
                    is_key_down: false,
                    changed_modifier: None,
                });
            }
            CGEventType::RightMouseDown if !modifiers.is_empty() => {
                let _ = state.event_sender.send(KeyEvent {
                    modifiers,
                    key: Some(Key::MouseRight),
                    is_key_down: true,
                    changed_modifier: None,
                });
            }
            CGEventType::RightMouseUp if !modifiers.is_empty() => {
                let _ = state.event_sender.send(KeyEvent {
                    modifiers,
                    key: Some(Key::MouseRight),
                    is_key_down: false,
                    changed_modifier: None,
                });
            }
            // Pass through unmodified left/right clicks
            CGEventType::LeftMouseDown
            | CGEventType::LeftMouseUp
            | CGEventType::RightMouseDown
            | CGEventType::RightMouseUp => {}
            CGEventType::OtherMouseDown => {
                let button_number = CGEvent::integer_value_field(
                    Some(cg_event),
                    CGEventField::MouseEventButtonNumber,
                );
                let key = match button_number {
                    2 => Some(Key::MouseMiddle),
                    3 => Some(Key::MouseX1),
                    4 => Some(Key::MouseX2),
                    _ => None, // Unknown button
                };
                if let Some(key) = key {
                    let _ = state.event_sender.send(KeyEvent {
                        modifiers,
                        key: Some(key),
                        is_key_down: true,
                        changed_modifier: None,
                    });
                }
            }
            CGEventType::OtherMouseUp => {
                let button_number = CGEvent::integer_value_field(
                    Some(cg_event),
                    CGEventField::MouseEventButtonNumber,
                );
                let key = match button_number {
                    2 => Some(Key::MouseMiddle),
                    3 => Some(Key::MouseX1),
                    4 => Some(Key::MouseX2),
                    _ => None,
                };
                if let Some(key) = key {
                    let _ = state.event_sender.send(KeyEvent {
                        modifiers,
                        key: Some(key),
                        is_key_down: false,
                        changed_modifier: None,
                    });
                }
            }
            // TapDisabledByTimeout/TapDisabledByUserInput are handled (and
            // returned from) before the state lock above.
            _ => {}
        }
    }

    if should_block {
        // Block the event from reaching other applications
        std::ptr::null_mut()
    } else {
        // Pass the event through unchanged
        event.as_ptr()
    }
}

/// Run the event tap in a dedicated thread
fn run_event_tap(
    state: Arc<Mutex<ListenerState>>,
    running: Arc<AtomicBool>,
    is_trusted: fn() -> bool,
    init_tx: Sender<std::result::Result<TapRunLoop, String>>,
) {
    // Event types we want to monitor
    let event_mask: CGEventMask = (1 << CGEventType::KeyDown.0)
        | (1 << CGEventType::KeyUp.0)
        | (1 << CGEventType::FlagsChanged.0)
        // Mouse buttons
        | (1 << CGEventType::LeftMouseDown.0)
        | (1 << CGEventType::LeftMouseUp.0)
        | (1 << CGEventType::RightMouseDown.0)
        | (1 << CGEventType::RightMouseUp.0)
        | (1 << CGEventType::OtherMouseDown.0)
        | (1 << CGEventType::OtherMouseUp.0);

    // Callback context, handed to the tap as a raw refcon pointer
    let ctx_ptr = Box::into_raw(Box::new(CallbackCtx::new(Arc::clone(&state), is_trusted)));

    let callback: CGEventTapCallBack = Some(event_tap_callback);

    // Use Default mode (not ListenOnly) to enable optional event blocking
    let tap: Option<CFRetained<CFMachPort>> = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            event_mask,
            callback,
            ctx_ptr as *mut c_void,
        )
    };

    let tap = match tap {
        Some(t) => t,
        None => {
            // Cleanup
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            let _ = init_tx.send(Err(
                "Failed to create event tap. Your terminal app may need accessibility permission in System Settings > Privacy & Security > Accessibility".to_string()
            ));
            return;
        }
    };

    // Give the callback the tap port so it can re-enable on TapDisabledBy*
    // pseudo-events. No race: callbacks only run on this thread's run loop,
    // which hasn't started yet.
    unsafe { (*ctx_ptr).tap.set(Some(NonNull::from(&*tap))) };

    // Create run loop source
    let source: Option<CFRetained<CFRunLoopSource>> =
        CFMachPort::new_run_loop_source(None, Some(&tap), 0);

    let source = match source {
        Some(s) => s,
        None => {
            unsafe {
                CFMachPort::invalidate(&tap);
                drop(Box::from_raw(ctx_ptr));
            }
            let _ = init_tx.send(Err("Failed to create run loop source".to_string()));
            return;
        }
    };

    // Get the current run loop and add the source
    let run_loop = CFRunLoop::current();

    // Unwrap the Option<CFRetained<CFRunLoop>> - current() should always succeed on a valid thread
    let run_loop = match run_loop {
        Some(rl) => rl,
        None => {
            unsafe {
                CFMachPort::invalidate(&tap);
                drop(Box::from_raw(ctx_ptr));
            }
            let _ = init_tx.send(Err("Failed to get current run loop".to_string()));
            return;
        }
    };

    run_loop.add_source(Some(&source), unsafe {
        objc2_core_foundation::kCFRunLoopCommonModes
    });

    // Follow accessibility permission changes (see CallbackCtx::check_access).
    TAP_CTX.with(|c| c.set(ctx_ptr));
    let access_observer = observe_access_changes(&run_loop);

    CGEvent::tap_enable(&tap, true);

    // Signal successful initialization, handing back this thread's run loop
    // so KeyboardListener::drop can stop it.
    let _ = init_tx.send(Ok(TapRunLoop(run_loop.clone())));

    // Park in the run loop: no periodic wakeups, no watchdog. v0.3.2 cycled
    // CFRunLoopRunInMode every 100ms and polled CGEventTapIsEnabled each
    // pass; that RPC leaked kernel IPC vouchers until macOS panicked with
    // "Cannot grow ipc space beyond IVAC_ENTRIES_MAX" (cjpais/Handy#1827),
    // and even the bare 100ms cycling cost ~10 mach messages/sec. Tap
    // recovery is event-driven in event_tap_callback; shutdown goes through
    // TapRunLoop::stop. Guarded by `running` in case the loop returns
    // without a stop request; bail out if the tap's port died so we don't
    // spin on a dead source.
    while running.load(std::sync::atomic::Ordering::SeqCst) {
        CFRunLoop::run();

        if !CFMachPort::is_valid(&tap) {
            break;
        }
    }

    // Cleanup
    if let Some(token) = access_observer {
        unsafe { notify_cancel(token) };
    }
    TAP_CTX.with(|c| c.set(std::ptr::null()));
    run_loop.remove_source(Some(&source), unsafe {
        objc2_core_foundation::kCFRunLoopCommonModes
    });
    CGEvent::tap_enable(&tap, false);
    CFMachPort::invalidate(&tap);
    unsafe {
        drop(Box::from_raw(ctx_ptr));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use objc2_core_foundation::CFRunLoopTimer;

    unsafe extern "C-unwind" fn noop_timer(_timer: *mut CFRunLoopTimer, _info: *mut c_void) {}

    /// The stop request must survive being issued before the run loop has
    /// been entered. A bare CFRunLoopStop is lost in that window (the stop
    /// flag lives in per-run data reset on entry), which would park the tap
    /// thread forever and hang KeyboardListener::drop. Needs no
    /// accessibility permission, so it runs everywhere including CI.
    #[test]
    fn stop_requested_before_run_entry_is_not_lost() {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let rl = CFRunLoop::current().expect("thread has a run loop");

            // A far-future timer keeps the mode non-empty so run_in_mode
            // actually blocks instead of returning Finished immediately.
            let timer = unsafe {
                CFRunLoopTimer::new(
                    None,
                    objc2_core_foundation::CFAbsoluteTimeGetCurrent() + 3600.0,
                    0.0,
                    0,
                    0,
                    Some(noop_timer),
                    std::ptr::null_mut(),
                )
            }
            .expect("create timer");
            rl.add_timer(Some(&timer), unsafe {
                objc2_core_foundation::kCFRunLoopDefaultMode
            });

            tx.send(TapRunLoop(rl.clone())).unwrap();

            // Guarantee the main thread's stop lands while this thread is
            // provably outside the run loop.
            thread::sleep(Duration::from_millis(200));

            let started = Instant::now();
            // Bounded run: if the stop request was lost this returns at the
            // 5s timeout and the elapsed assertion below fails, instead of
            // hanging the test.
            CFRunLoop::run_in_mode(
                unsafe { objc2_core_foundation::kCFRunLoopDefaultMode },
                5.0,
                false,
            );
            started.elapsed()
        });

        let run_loop = rx.recv().expect("run loop handle");
        run_loop.stop(); // lands before the thread enters the run loop

        let elapsed = handle.join().expect("tap thread panicked");
        assert!(
            elapsed < Duration::from_secs(2),
            "stop issued before run-loop entry was lost; loop ran for {elapsed:?}"
        );
    }

    unsafe extern "C-unwind" fn noop_callback(
        _proxy: CGEventTapProxy,
        _event_type: CGEventType,
        event: NonNull<CGEvent>,
        _user_info: *mut c_void,
    ) -> *mut CGEvent {
        event.as_ptr()
    }

    /// A real (listen-only) event tap, or None when the test runner has no
    /// accessibility permission (CI, unprivileged terminals) — tests skip.
    fn create_test_tap() -> Option<CFRetained<CFMachPort>> {
        if !check_accessibility() {
            eprintln!("SKIPPED: accessibility permission not granted to the test runner");
            return None;
        }
        unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::ListenOnly,
                1 << CGEventType::KeyDown.0,
                Some(noop_callback),
                std::ptr::null_mut(),
            )
        }
    }

    fn make_ctx(tap: &CFRetained<CFMachPort>) -> CallbackCtx {
        make_ctx_trusting(Some(tap), || true)
    }

    fn make_ctx_trusting(
        tap: Option<&CFRetained<CFMachPort>>,
        is_trusted: fn() -> bool,
    ) -> CallbackCtx {
        let (tx, _rx) = mpsc::channel();
        let ctx = CallbackCtx::new(
            Arc::new(Mutex::new(ListenerState::new(tx, None))),
            is_trusted,
        );
        ctx.tap.set(tap.map(|tap| NonNull::from(&**tap)));
        ctx
    }

    fn deliver_tap_disabled(ctx: &CallbackCtx, event_type: CGEventType) {
        let event = CGEvent::new(None).expect("failed to create CGEvent");
        let returned = unsafe {
            event_tap_callback(
                std::ptr::null_mut(),
                event_type,
                NonNull::from(&*event),
                ctx as *const CallbackCtx as *mut c_void,
            )
        };
        assert_eq!(
            returned,
            NonNull::from(&*event).as_ptr(),
            "pseudo-events must be passed through, not blocked"
        );
    }

    /// Recovery is event-driven now (no polling watchdog): receiving a
    /// TapDisabledBy* pseudo-event must re-enable the tap from the callback.
    #[test]
    fn tap_disabled_pseudo_event_reenables_tap() {
        let Some(tap) = create_test_tap() else { return };

        for event_type in [
            CGEventType::TapDisabledByTimeout,
            CGEventType::TapDisabledByUserInput,
        ] {
            let ctx = make_ctx(&tap);
            CGEvent::tap_enable(&tap, false);
            assert!(!CGEvent::tap_is_enabled(&tap));

            deliver_tap_disabled(&ctx, event_type);

            assert!(
                CGEvent::tap_is_enabled(&tap),
                "callback must re-enable the tap after {event_type:?}"
            );
        }
    }

    /// Re-enabling must not depend on the state mutex being healthy: a
    /// poisoned mutex (a panic on some other thread holding it) must not
    /// leave the tap permanently dead.
    #[test]
    fn tap_reenabled_even_with_poisoned_state_mutex() {
        let Some(tap) = create_test_tap() else { return };

        let ctx = make_ctx(&tap);
        let state = Arc::clone(&ctx.state);
        let _ = thread::spawn(move || {
            let _guard = state.lock().unwrap();
            panic!("poison the listener state mutex");
        })
        .join();
        assert!(ctx.state.lock().is_err(), "mutex should be poisoned");

        CGEvent::tap_enable(&tap, false);
        assert!(!CGEvent::tap_is_enabled(&tap));

        deliver_tap_disabled(&ctx, CGEventType::TapDisabledByTimeout);

        assert!(
            CGEvent::tap_is_enabled(&tap),
            "re-enable must happen even when the state lock is unusable"
        );
    }

    /// The pseudo-event handler must reconcile modifier state (the original
    /// purpose of PR #4): stale tracked modifiers with no physically-held
    /// keys must be cleared.
    #[test]
    fn tap_disabled_pseudo_event_reconciles_modifiers() {
        let Some(tap) = create_test_tap() else { return };

        let ctx = make_ctx(&tap);
        ctx.state.lock().unwrap().current_modifiers = Modifiers::CTRL_LEFT | Modifiers::SHIFT_RIGHT;

        deliver_tap_disabled(&ctx, CGEventType::TapDisabledByTimeout);

        // No modifier keys are physically held while tests run, so
        // reconciliation against OS flags must clear the stale state.
        assert_eq!(
            ctx.state.lock().unwrap().current_modifiers,
            Modifiers::empty(),
            "stale modifiers must be reconciled away on tap-disable"
        );
    }

    // ---- Accessibility permission revoked while running (cjpais/Handy#1281) ----

    /// The probe agrees with AXIsProcessTrusted while that one is fresh (at
    /// startup), with or without the permission.
    #[test]
    fn active_tap_probe_matches_the_permission() {
        assert_eq!(may_run_active_tap(), check_accessibility());
    }

    #[test]
    fn access_change_subscription_registers_and_cancels() {
        let run_loop = CFRunLoop::current().expect("run loop");
        let token = observe_access_changes(&run_loop).expect("notify registration");
        assert_eq!(unsafe { notify_cancel(token) }, 0);
    }

    thread_local! {
        static FAKE_TRUSTED: Cell<bool> = const { Cell::new(true) };
    }
    fn fake_trusted() -> bool {
        FAKE_TRUSTED.with(Cell::get)
    }

    /// Revoked: the tap goes off, and a TapDisabledBy* pseudo-event must not
    /// put it back in front of all input (that froze the Mac). Granted again:
    /// it comes back, with the modifier state re-read. The tap itself is only
    /// checked when the test runner has the permission.
    #[test]
    fn tap_follows_the_permission() {
        let tap = create_test_tap();
        let ctx = make_ctx_trusting(tap.as_ref(), fake_trusted);
        let assert_tap_enabled = |expected: bool| {
            assert_eq!(ctx.paused.get(), !expected);
            if let Some(tap) = &tap {
                assert_eq!(CGEvent::tap_is_enabled(tap), expected);
            }
        };

        FAKE_TRUSTED.with(|t| t.set(false));
        ctx.check_access();
        assert_tap_enabled(false);
        for event_type in [
            CGEventType::TapDisabledByTimeout,
            CGEventType::TapDisabledByUserInput,
        ] {
            deliver_tap_disabled(&ctx, event_type);
            assert_tap_enabled(false);
        }

        ctx.state.lock().unwrap().current_modifiers = Modifiers::CTRL_LEFT;
        FAKE_TRUSTED.with(|t| t.set(true));
        ctx.check_access();
        assert_tap_enabled(true);
        assert_eq!(
            ctx.state.lock().unwrap().current_modifiers,
            Modifiers::empty()
        );
    }

    /// While paused, a recheck brings the tap back once the permission
    /// returns, even without a tccd notification. A recheck chain left from
    /// an earlier pause does nothing.
    #[test]
    fn paused_recheck_resumes_and_stale_chains_stop() {
        let set_trusted = |trusted| FAKE_TRUSTED.with(|t| t.set(trusted));
        let tap = create_test_tap();
        let ctx = make_ctx_trusting(tap.as_ref(), fake_trusted);

        set_trusted(false);
        ctx.check_access();
        let first = ctx.pause_epoch.get();
        ctx.recheck_while_paused(first, 0);
        assert!(ctx.paused.get(), "still revoked: stays paused");

        set_trusted(true);
        ctx.check_access();
        set_trusted(false);
        ctx.check_access();
        assert_ne!(ctx.pause_epoch.get(), first, "a new pause, a new chain");

        set_trusted(true);
        ctx.recheck_while_paused(first, 3);
        assert!(ctx.paused.get(), "the stale chain does nothing");
        ctx.recheck_while_paused(ctx.pause_epoch.get(), 0);
        assert!(!ctx.paused.get(), "the current chain resumes the tap");
    }

    static E2E_TRUSTED: AtomicBool = AtomicBool::new(true);
    fn e2e_trusted() -> bool {
        E2E_TRUSTED.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// End to end on the real tap thread, with injected F20 presses: a revoke
    /// stops the events without stopping the thread, a grant brings them
    /// back, and a change the first check missed is caught by the second.
    #[test]
    #[ignore = "needs accessibility permission, injects key events; run: cargo test --lib -- --ignored"]
    fn revoke_pauses_and_grant_resumes_the_tap_thread() {
        let set_trusted = |trusted| E2E_TRUSTED.store(trusted, std::sync::atomic::Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(ListenerState::new(tx, None)));
        let running = Arc::new(AtomicBool::new(true));
        let (init_tx, init_rx) = mpsc::channel();
        let thread_running = Arc::clone(&running);
        let handle =
            thread::spawn(move || run_event_tap(state, thread_running, e2e_trusted, init_tx));
        let run_loop = init_rx.recv().unwrap().expect("tap created");

        let f20_arrives = || {
            thread::sleep(Duration::from_millis(100));
            let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
            for key_down in [true, false] {
                let event = CGEvent::new_keyboard_event(source.as_deref(), 0x5A, key_down)
                    .expect("failed to create keyboard event");
                CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
            }
            thread::sleep(Duration::from_millis(200));
            // Drain the channel, so the next call only sees its own presses.
            rx.try_iter().filter(|e| e.key == Some(Key::F20)).count() > 0
        };
        assert!(f20_arrives(), "trusted: events arrive");

        set_trusted(false);
        run_loop.on_access_changed();
        assert!(!f20_arrives(), "revoked: the tap is off");
        assert!(!handle.is_finished(), "revoked: the thread keeps running");

        set_trusted(true);
        run_loop.on_access_changed();
        assert!(f20_arrives(), "granted again: events are back");

        // The first check still gets the old answer.
        run_loop.on_access_changed();
        thread::sleep(Duration::from_millis(100));
        set_trusted(false);
        thread::sleep(Duration::from_millis(600));
        assert!(!f20_arrives(), "the second check caught the revoke");

        // Granted again without a tccd notification: the paused recheck
        // (first one 1s after the pause) brings the tap back.
        set_trusted(true);
        thread::sleep(Duration::from_millis(1500));
        assert!(f20_arrives(), "the paused recheck resumed the tap");

        running.store(false, std::sync::atomic::Ordering::SeqCst);
        run_loop.stop();
        handle.join().unwrap();
    }

    // ---- Per-press blocking (cjpais/Handy#2228) ----
    //
    // These drive the real tap callback with synthetic CGEvents, so they need
    // no accessibility permission and run everywhere.

    const VK_SPACE: u16 = 0x31;
    const VK_A: u16 = 0x00;

    /// Super-key style modifiers: added to key events' flags, with no
    /// FlagsChanged events (what Vorssaint and similar remappers do).
    fn hyper() -> CGEventFlags {
        CGEventFlags::MaskControl
            | CGEventFlags::MaskAlternate
            | CGEventFlags::MaskShift
            | CGEventFlags::MaskCommand
    }

    fn blocking_ctx(hotkeys: &[&str]) -> (CallbackCtx, Receiver<KeyEvent>, BlockingHotkeys) {
        let (tx, rx) = mpsc::channel();
        let set: BlockingHotkeys = Arc::new(Mutex::new(
            hotkeys
                .iter()
                .map(|h| h.parse().expect("hotkey parses"))
                .collect(),
        ));
        let ctx = CallbackCtx::new(
            Arc::new(Mutex::new(ListenerState::new(tx, Some(Arc::clone(&set))))),
            || true,
        );
        (ctx, rx, set)
    }

    /// Deliver one keyboard event to the callback; returns whether it was blocked.
    fn send_key(ctx: &CallbackCtx, keycode: u16, phase: PressPhase, flags: CGEventFlags) -> bool {
        let event = CGEvent::new_keyboard_event(None, keycode, phase != PressPhase::Up)
            .expect("failed to create keyboard event");
        CGEvent::set_flags(Some(&event), flags);
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::KeyboardEventAutorepeat,
            i64::from(phase == PressPhase::Repeat),
        );
        let event_type = if phase == PressPhase::Up {
            CGEventType::KeyUp
        } else {
            CGEventType::KeyDown
        };
        let returned = unsafe {
            event_tap_callback(
                std::ptr::null_mut(),
                event_type,
                NonNull::from(&*event),
                ctx as *const CallbackCtx as *mut c_void,
            )
        };
        returned.is_null()
    }

    use PressPhase::{Down, Repeat, Up};

    #[test]
    fn press_blocking_decision_table() {
        let mut p = PressBlocking::default();
        // Blocked press: repeats and key-up follow it.
        assert!(p.decide(1, Down, true));
        assert!(p.decide(1, Repeat, false));
        assert!(p.decide(1, Up, false));
        // Passed press: repeats are judged on their own; key-up follows it.
        assert!(!p.decide(1, Down, false));
        assert!(!p.decide(1, Repeat, false));
        assert!(p.decide(1, Repeat, true));
        assert!(!p.decide(1, Up, true));
        // No recorded press: judged on its own, as before.
        assert!(p.decide(2, Repeat, true));
        assert!(!p.decide(2, Repeat, false));
        assert!(p.decide(2, Up, true));
        assert!(!p.decide(2, Up, false));
        // Key-up consumes the decision.
        assert!(p.decide(3, Down, true));
        assert!(p.decide(3, Up, false));
        assert!(!p.decide(3, Up, false));
        // Keys are independent.
        assert!(p.decide(4, Down, true));
        assert!(!p.decide(5, Down, false));
        assert!(p.decide(4, Repeat, false));
        assert!(!p.decide(5, Repeat, false));
        // forget_all drops everything.
        p.forget_all();
        assert!(p.decided.is_empty());
    }

    /// cjpais/Handy#2228: the modifiers vanish mid-hold (Vorssaint's watchdog
    /// stops adding them). The hotkey is still pressed, so its key's repeats
    /// and key-up must stay blocked instead of typing into the focused app.
    #[test]
    fn modifiers_dropping_mid_hold_keep_the_press_blocked() {
        let (ctx, _rx, _set) = blocking_ctx(&["Ctrl+Opt+Shift+Cmd+Space"]);
        assert!(send_key(&ctx, VK_SPACE, Down, hyper()));
        assert!(send_key(&ctx, VK_SPACE, Repeat, hyper()));
        assert!(
            send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::empty()),
            "repeat leaked"
        );
        assert!(
            send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::empty()),
            "repeat leaked"
        );
        assert!(
            send_key(&ctx, VK_SPACE, Up, CGEventFlags::empty()),
            "key-up leaked"
        );
    }

    /// Releasing the modifier before the key: the key-up belongs to a blocked
    /// press and must not reach the app as an orphan.
    #[test]
    fn modifier_released_first_does_not_leak_key_up() {
        let (ctx, _rx, _set) = blocking_ctx(&["Cmd+Space"]);
        assert!(send_key(&ctx, VK_SPACE, Down, CGEventFlags::MaskCommand));
        assert!(send_key(&ctx, VK_SPACE, Up, CGEventFlags::empty()));
    }

    /// Space pressed just before Opt, then held: the repeats match the hotkey
    /// (the manager fires on them) and are blocked, but the key-up passes,
    /// since the app saw the key-down and would otherwise keep the key down.
    #[test]
    fn key_before_modifier_blocks_matching_repeats_but_not_key_up() {
        let (ctx, _rx, _set) = blocking_ctx(&["Opt+Space"]);
        assert!(!send_key(&ctx, VK_SPACE, Down, CGEventFlags::empty()));
        assert!(!send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::empty()));
        assert!(send_key(
            &ctx,
            VK_SPACE,
            Repeat,
            CGEventFlags::MaskAlternate
        ));
        assert!(send_key(
            &ctx,
            VK_SPACE,
            Repeat,
            CGEventFlags::MaskAlternate
        ));
        assert!(!send_key(&ctx, VK_SPACE, Up, CGEventFlags::MaskAlternate));
    }

    /// The ordinary case is unchanged.
    #[test]
    fn plain_hotkey_press_is_blocked_and_other_keys_pass() {
        let (ctx, _rx, _set) = blocking_ctx(&["Cmd+Space"]);
        assert!(send_key(&ctx, VK_SPACE, Down, CGEventFlags::MaskCommand));
        assert!(send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::MaskCommand));
        assert!(send_key(&ctx, VK_SPACE, Up, CGEventFlags::MaskCommand));

        assert!(!send_key(&ctx, VK_A, Down, CGEventFlags::MaskCommand));
        assert!(!send_key(&ctx, VK_A, Up, CGEventFlags::MaskCommand));
        assert!(!send_key(&ctx, VK_SPACE, Down, CGEventFlags::empty()));
        assert!(!send_key(&ctx, VK_SPACE, Up, CGEventFlags::empty()));
    }

    /// A press whose key-down we never saw (listener started mid-hold) has no
    /// decision; its events are judged on their own modifiers, as before.
    #[test]
    fn unseen_press_falls_back_to_modifier_matching() {
        let (ctx, _rx, _set) = blocking_ctx(&["Cmd+Space"]);
        assert!(send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::MaskCommand));
        assert!(!send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::empty()));
        assert!(!send_key(&ctx, VK_SPACE, Up, CGEventFlags::empty()));
    }

    /// A missed key-up must not decide a later press: every fresh key-down
    /// decides anew.
    #[test]
    fn fresh_press_decides_anew_after_a_missed_key_up() {
        let (ctx, _rx, _set) = blocking_ctx(&["Cmd+Space"]);
        assert!(send_key(&ctx, VK_SPACE, Down, CGEventFlags::MaskCommand));
        // (key-up lost)
        assert!(!send_key(&ctx, VK_SPACE, Down, CGEventFlags::empty()));
        assert!(!send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::empty()));
        assert!(!send_key(&ctx, VK_SPACE, Up, CGEventFlags::empty()));
    }

    /// While the tap was disabled events may have been missed, so decisions
    /// are forgotten and events fall back to modifier matching.
    #[test]
    fn tap_disable_forgets_press_decisions() {
        let (ctx, _rx, _set) = blocking_ctx(&["Cmd+Space"]);
        assert!(send_key(&ctx, VK_SPACE, Down, CGEventFlags::MaskCommand));
        deliver_tap_disabled(&ctx, CGEventType::TapDisabledByTimeout);
        assert!(ctx.presses.borrow().decided.is_empty());
        assert!(!send_key(&ctx, VK_SPACE, Up, CGEventFlags::empty()));
    }

    /// Unregistering a hotkey mid-press still blocks that press's key-up, so
    /// the app never sees a key-up without its key-down.
    #[test]
    fn hotkey_unregistered_mid_press_still_blocks_its_key_up() {
        let (ctx, _rx, set) = blocking_ctx(&["Cmd+Space"]);
        assert!(send_key(&ctx, VK_SPACE, Down, CGEventFlags::MaskCommand));
        set.lock().unwrap().clear();
        assert!(send_key(&ctx, VK_SPACE, Up, CGEventFlags::MaskCommand));
        // The next press sees the new hotkey set.
        assert!(!send_key(&ctx, VK_SPACE, Down, CGEventFlags::MaskCommand));
    }

    /// Only blocking changed: the events reported to the manager are the same
    /// as before, modifiers included.
    #[test]
    fn reported_events_are_unchanged() {
        let (ctx, rx, _set) = blocking_ctx(&["Cmd+Space"]);
        send_key(&ctx, VK_SPACE, Down, CGEventFlags::MaskCommand);
        send_key(&ctx, VK_SPACE, Repeat, CGEventFlags::empty());
        send_key(&ctx, VK_SPACE, Up, CGEventFlags::empty());
        let events: Vec<_> = rx
            .try_iter()
            .map(|e| (e.key, e.is_key_down, e.modifiers))
            .collect();
        assert_eq!(
            events,
            vec![
                (Some(Key::Space), true, Modifiers::CMD_LEFT),
                (Some(Key::Space), true, Modifiers::empty()),
                (Some(Key::Space), false, Modifiers::empty()),
            ]
        );
    }

    const KC_A: u16 = 0x00;
    const KC_RIGHT_CTRL: u16 = 0x3E;
    const FLAG_CONTROL: u64 = CGEventFlags::MaskControl.0;
    const FLAG_COMMAND: u64 = CGEventFlags::MaskCommand.0;
    const HARDWARE: i64 = 0;

    fn own() -> i64 {
        i64::from(std::process::id())
    }

    fn make_ctx_with_events() -> (CallbackCtx, Receiver<KeyEvent>) {
        let (tx, rx) = mpsc::channel();
        let ctx = CallbackCtx::new(Arc::new(Mutex::new(ListenerState::new(tx, None))), || true);
        (ctx, rx)
    }

    /// Run one keyboard event through the tap callback and return what it
    /// emitted. The event is never posted, so no accessibility permission is
    /// needed.
    fn deliver(
        ctx: &CallbackCtx,
        rx: &Receiver<KeyEvent>,
        event_type: CGEventType,
        keycode: u16,
        flags: u64,
        source_pid: i64,
    ) -> Vec<KeyEvent> {
        let event = CGEvent::new_keyboard_event(None, keycode, true).expect("create CGEvent");
        CGEvent::set_type(Some(&event), event_type);
        CGEvent::set_flags(Some(&event), CGEventFlags(flags));
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::EventSourceUnixProcessID,
            source_pid,
        );
        unsafe {
            event_tap_callback(
                std::ptr::null_mut(),
                event_type,
                NonNull::from(&*event),
                ctx as *const CallbackCtx as *mut c_void,
            );
        }
        rx.try_iter().collect()
    }

    /// Text we type with enigo (flags forced to zero) while the user holds a
    /// modifier-only hotkey must not clear that modifier, or the release is
    /// reported as a press (cjpais/Handy#2501).
    #[test]
    fn own_posted_key_event_does_not_clear_a_held_modifier() {
        let (ctx, rx) = make_ctx_with_events();
        let flags_changed = CGEventType::FlagsChanged;

        let down = deliver(
            &ctx,
            &rx,
            flags_changed,
            KC_RIGHT_CTRL,
            FLAG_CONTROL,
            HARDWARE,
        );
        assert!(down[0].is_key_down);

        deliver(&ctx, &rx, CGEventType::KeyDown, KC_A, 0, own());
        assert_eq!(
            ctx.state.lock().unwrap().current_modifiers,
            Modifiers::CTRL_RIGHT
        );

        let up = deliver(&ctx, &rx, flags_changed, KC_RIGHT_CTRL, 0, HARDWARE);
        assert_eq!(up.len(), 1);
        assert!(!up[0].is_key_down);
        assert_eq!(up[0].modifiers, Modifiers::empty());
    }

    /// Our own posted events are still reported with their own flags.
    #[test]
    fn own_posted_key_event_reports_modifiers_from_its_own_flags() {
        let (ctx, rx) = make_ctx_with_events();
        deliver(
            &ctx,
            &rx,
            CGEventType::FlagsChanged,
            KC_RIGHT_CTRL,
            FLAG_CONTROL,
            HARDWARE,
        );

        let plain = deliver(&ctx, &rx, CGEventType::KeyDown, KC_A, 0, own());
        assert_eq!(plain[0].modifiers, Modifiers::empty());

        let with_cmd = deliver(&ctx, &rx, CGEventType::KeyDown, KC_A, FLAG_COMMAND, own());
        assert_eq!(with_cmd[0].modifiers, Modifiers::CMD_LEFT);
    }

    /// Events from any other source still reconcile tracked state: a stale
    /// modifier is cleared and a missed press is filled in.
    #[test]
    fn other_key_events_still_reconcile_modifiers() {
        let (ctx, rx) = make_ctx_with_events();
        let other = own() + 1;
        ctx.state.lock().unwrap().current_modifiers = Modifiers::SHIFT_LEFT;

        deliver(&ctx, &rx, CGEventType::KeyDown, KC_A, FLAG_CONTROL, other);
        assert_eq!(
            ctx.state.lock().unwrap().current_modifiers,
            Modifiers::CTRL_LEFT
        );
    }

    const KC_FN: u16 = 0x3F;
    const FLAG_FN: u64 = CGEventFlags::MaskSecondaryFn.0;

    /// (is_key_down, modifiers) of the event a Fn FlagsChanged emits.
    fn fn_event(ctx: &CallbackCtx, rx: &Receiver<KeyEvent>, flags: u64) -> (bool, Modifiers) {
        let events = deliver(ctx, rx, CGEventType::FlagsChanged, KC_FN, flags, HARDWARE);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].changed_modifier, Some(Modifiers::FN));
        (events[0].is_key_down, events[0].modifiers)
    }

    /// A missed Fn release must not invert later presses: reconcile_modifiers
    /// doesn't cover Fn, so a Fn hotkey stayed dead until restart (#44).
    #[test]
    fn missed_fn_release_does_not_invert_later_presses() {
        let (ctx, rx) = make_ctx_with_events();
        assert_eq!(fn_event(&ctx, &rx, FLAG_FN), (true, Modifiers::FN));
        // Release missed.
        assert_eq!(fn_event(&ctx, &rx, FLAG_FN), (true, Modifiers::FN));
        assert_eq!(fn_event(&ctx, &rx, 0), (false, Modifiers::empty()));
        assert_eq!(fn_event(&ctx, &rx, FLAG_FN), (true, Modifiers::FN));
        assert_eq!(fn_event(&ctx, &rx, 0), (false, Modifiers::empty()));
    }

    /// Same when the first Fn event seen is a release (Fn held at startup).
    #[test]
    fn missed_fn_press_does_not_invert_later_presses() {
        let (ctx, rx) = make_ctx_with_events();
        assert_eq!(fn_event(&ctx, &rx, 0), (false, Modifiers::empty()));
        assert_eq!(fn_event(&ctx, &rx, FLAG_FN), (true, Modifiers::FN));
        assert_eq!(fn_event(&ctx, &rx, 0), (false, Modifiers::empty()));
    }

    #[test]
    fn fn_combines_with_a_held_modifier() {
        let (ctx, rx) = make_ctx_with_events();
        deliver(
            &ctx,
            &rx,
            CGEventType::FlagsChanged,
            KC_RIGHT_CTRL,
            FLAG_CONTROL,
            HARDWARE,
        );
        assert_eq!(
            fn_event(&ctx, &rx, FLAG_CONTROL | FLAG_FN),
            (true, Modifiers::CTRL_RIGHT | Modifiers::FN)
        );
        assert_eq!(
            fn_event(&ctx, &rx, FLAG_CONTROL),
            (false, Modifiers::CTRL_RIGHT)
        );
    }
}
