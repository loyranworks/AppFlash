use crate::{
    platform::LETTER_KEY_CODES,
    runtime::{self, Data, KeyEvent, Runtime},
};
use objc2_app_kit::NSWorkspace;
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::c_void,
    ptr::{null, null_mut},
    sync::{atomic::Ordering, Arc},
};

const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const TAP_DISABLED_BY_TIMEOUT: u32 = u32::MAX - 1;
const TAP_DISABLED_BY_USER_INPUT: u32 = u32::MAX;
const KEYBOARD_AUTOREPEAT: u32 = 8;
const KEYBOARD_KEYCODE: u32 = 9;
const SESSION_EVENT_TAP: u32 = 1;
const HEAD_INSERT_EVENT_TAP: u32 = 0;
const ACTIVE_EVENT_TAP: u32 = 0;
const MODIFIERS: [(&str, u64); 4] = [
    ("Shift", 1 << 17),
    ("Control", 1 << 18),
    ("Alt", 1 << 19),
    ("Super", 1 << 20),
];
const MODIFIER_MASK: u64 = 0b1111 << 17;

type Event = *mut c_void;
type TapPort = *mut c_void;
type TapCallback = unsafe extern "C" fn(*mut c_void, u32, Event, *mut c_void) -> Event;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        location: u32,
        placement: u32,
        options: u32,
        mask: u64,
        callback: TapCallback,
        context: *mut c_void,
    ) -> TapPort;
    fn CGEventTapEnable(port: TapPort, enable: bool);
    fn CGEventGetFlags(event: Event) -> u64;
    fn CGEventGetIntegerValueField(event: Event, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: TapPort,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: TapPort);
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRelease(object: *const c_void);
}

#[derive(Default)]
struct CapturedKeys(HashMap<u16, String>);

impl CapturedKeys {
    fn press(
        &mut self,
        code: u16,
        repeat: bool,
        dispatch: impl FnOnce() -> Option<String>,
    ) -> bool {
        if repeat {
            return self.0.contains_key(&code);
        }
        // A fresh key-down also repairs state after a missed key-up.
        self.0.remove(&code);
        let Some(id) = dispatch() else {
            return false;
        };
        self.0.insert(code, id);
        true
    }

    fn release(&mut self, code: u16) -> Option<String> {
        self.0.remove(&code)
    }
}

struct Tap {
    port: TapPort,
    runtime: Arc<Runtime>,
    keys: RefCell<CapturedKeys>,
}

struct TapHandle(*mut Tap);

impl Drop for TapHandle {
    fn drop(&mut self) {
        unsafe {
            let port = (*self.0).port;
            // Invalidation detaches the source before the callback context is freed.
            if !port.is_null() {
                CFMachPortInvalidate(port);
                CFRelease(port);
            }
            drop(Box::from_raw(self.0));
        }
    }
}

thread_local! {
    static TAP: RefCell<Option<TapHandle>> = const { RefCell::new(None) };
}

pub fn start(runtime: Arc<Runtime>) {
    // The tap, its context and the run-loop callbacks all belong to the main thread.
    let tap = TapHandle(Box::into_raw(Box::new(Tap {
        port: null_mut(),
        runtime,
        keys: RefCell::default(),
    })));
    unsafe {
        let port = CGEventTapCreate(
            SESSION_EVENT_TAP,
            HEAD_INSERT_EVENT_TAP,
            ACTIVE_EVENT_TAP,
            (1 << KEY_DOWN) | (1 << KEY_UP),
            callback,
            tap.0.cast(),
        );
        (*tap.0).port = port;
        if port.is_null() {
            crate::diagnostics::record(
                "remote-shortcuts.unavailable",
                "macOS keyboard event tap unavailable; check AppFlash Accessibility permission",
            );
            return;
        }
        let source = CFMachPortCreateRunLoopSource(null(), port, 0);
        if source.is_null() {
            crate::diagnostics::record("remote-shortcuts.unavailable", "event source unavailable");
            return;
        }
        CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
        CFRelease(source);
        CGEventTapEnable(port, true);
    }
    TAP.with(|slot| *slot.borrow_mut() = Some(tap));
}

pub fn stop() {
    TAP.with(|slot| slot.borrow_mut().take());
}

unsafe extern "C" fn callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: Event,
    context: *mut c_void,
) -> Event {
    let tap = unsafe { &*context.cast::<Tap>() };
    let Ok(mut keys) = tap.keys.try_borrow_mut() else {
        return event;
    };
    if matches!(
        event_type,
        TAP_DISABLED_BY_TIMEOUT | TAP_DISABLED_BY_USER_INPUT
    ) {
        keys.0.clear();
        unsafe { CGEventTapEnable(tap.port, true) };
        return event;
    }
    if event.is_null() {
        return event;
    }
    let code = unsafe { CGEventGetIntegerValueField(event, KEYBOARD_KEYCODE) } as u16;
    let consumed = match event_type {
        KEY_DOWN => {
            let repeat = unsafe { CGEventGetIntegerValueField(event, KEYBOARD_AUTOREPEAT) } != 0;
            keys.press(code, repeat, || {
                let flags = unsafe { CGEventGetFlags(event) };
                capture_press(&tap.runtime, code, flags)
            })
        }
        KEY_UP => keys.release(code).is_some_and(|id| {
            let _ = tap.runtime.sender.send(KeyEvent::Release(id));
            true
        }),
        _ => false,
    };
    if consumed {
        null_mut()
    } else {
        event
    }
}

fn capture_press(runtime: &Runtime, code: u16, flags: u64) -> Option<String> {
    if flags & MODIFIER_MASK == 0 || runtime.changing.load(Ordering::SeqCst) {
        return None;
    }
    // The event tap must never wait for a settings update or native window work.
    let data = runtime.data.try_lock().ok()?;
    let id = registered_target(&data, code, flags)?.to_owned();
    let bundle = NSWorkspace::sharedWorkspace()
        .frontmostApplication()?
        .bundleIdentifier()?;
    if !matches!(
        bundle.to_string().as_str(),
        "com.apple.ScreenSharing" | "com.netease.uuremote"
    ) {
        return None;
    }
    runtime::queue_hotkey(runtime, id.clone(), true);
    Some(id)
}

fn registered_target(data: &Data, code: u16, flags: u64) -> Option<&str> {
    if data.paused {
        return None;
    }
    let prefix = MODIFIERS
        .iter()
        .filter(|(name, _)| data.config.prefix.iter().any(|modifier| modifier == name))
        .fold(0, |mask, (_, flag)| mask | flag);
    if flags & MODIFIER_MASK != prefix {
        return None;
    }
    let letter = b'A' + LETTER_KEY_CODES.iter().position(|&key| key == code)? as u8;
    if !data
        .registered
        .iter()
        .any(|key| key.as_bytes().last() == Some(&letter))
    {
        return None;
    }
    data.config
        .apps
        .iter()
        .find(|entry| entry.letter.as_bytes() == [letter])
        .map(|entry| entry.id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppEntry, Config};

    #[test]
    fn captured_press_owns_repeats_and_release_even_after_focus_changes() {
        let mut keys = CapturedKeys::default();
        assert!(keys.press(0, false, || Some("finder".into())));
        assert!(keys.press(0, true, || panic!("repeat dispatched a second switch")));
        assert_eq!(keys.release(0).as_deref(), Some("finder"));
        assert_eq!(keys.release(0), None);
    }

    #[test]
    fn unmatched_keys_and_repeats_from_before_capture_pass_through() {
        let mut keys = CapturedKeys::default();
        assert!(!keys.press(11, false, || None));
        assert!(!keys.press(11, true, || panic!("repeat captured without key-down")));
        assert_eq!(keys.release(11), None);
    }

    #[test]
    fn capture_requires_exact_prefix_and_a_currently_registered_letter() {
        let config = Config {
            prefix: vec!["Alt".into(), "Control".into()],
            apps: [("A", "finder"), ("B", "browser")]
                .into_iter()
                .map(|(letter, id)| AppEntry {
                    letter: letter.into(),
                    id: id.into(),
                    name: id.into(),
                    path: format!("/Applications/{id}.app"),
                })
                .collect(),
            ..Config::default()
        };
        let mut data = Data {
            registered: vec![config.shortcuts()[0].0.clone()],
            config,
            paused: false,
            startup_error: None,
            unreadable: false,
        };
        let option_control = (1 << 18) | (1 << 19);
        assert_eq!(registered_target(&data, 0, option_control), Some("finder"));
        assert_eq!(
            registered_target(&data, 0, option_control | (1 << 16)),
            Some("finder")
        );
        assert_eq!(
            registered_target(&data, 0, option_control | (1 << 20)),
            None
        );
        assert_eq!(registered_target(&data, 0, 1 << 19), None);
        assert_eq!(registered_target(&data, 11, option_control), None);
        data.paused = true;
        assert_eq!(registered_target(&data, 0, option_control), None);
    }
}
