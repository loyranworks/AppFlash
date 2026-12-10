const MODIFIER_NAMES: [&str; 4] = ["Control", "Alt", "Shift", "Super"];

fn matches_registered(
    prefix: &[String],
    registered: &[String],
    modifiers: [[bool; 2]; 4],
    letter: u8,
) -> bool {
    MODIFIER_NAMES
        .into_iter()
        .zip(modifiers)
        .all(|(name, [left, right])| {
            (left || right) == prefix.iter().any(|modifier| modifier == name)
        })
        && registered
            .iter()
            .any(|key| key.as_bytes().last() == Some(&letter))
}

fn is_uu_remote(path: &str) -> bool {
    let executable = path.rsplit(['\\', '/']).next().unwrap_or_default();
    ["GameViewer.exe", "GameViewerServer.exe"]
        .iter()
        .any(|name| executable.eq_ignore_ascii_case(name))
}

#[derive(Default)]
struct LetterKeys {
    down: u32,
    captured: u32,
}

impl LetterKeys {
    fn press(&mut self, letter: u8, capture: impl FnOnce() -> bool) -> bool {
        let bit = 1 << (letter - b'A');
        if self.down & bit != 0 {
            return self.captured & bit != 0;
        }
        self.down |= bit;
        if capture() {
            self.captured |= bit;
            return true;
        }
        false
    }

    fn release(&mut self, letter: u8) -> bool {
        let bit = 1 << (letter - b'A');
        let captured = self.captured & bit != 0;
        self.down &= !bit;
        self.captured &= !bit;
        captured
    }
}

#[cfg(windows)]
pub use native::{start, stop};

#[cfg(windows)]
mod native {
    use super::{is_uu_remote, matches_registered, LetterKeys};
    use crate::{
        platform,
        runtime::{self, Runtime},
    };
    use std::{
        cell::RefCell,
        ptr::null_mut,
        sync::{
            atomic::{AtomicU32, Ordering},
            Arc,
        },
    };
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU,
                VK_RSHIFT, VK_RWIN,
            },
            WindowsAndMessaging::*,
        },
    };

    // Same order as MODIFIER_NAMES.
    const MODIFIER_KEYS: [(u16, u16); 4] = [
        (VK_LCONTROL, VK_RCONTROL),
        (VK_LMENU, VK_RMENU),
        (VK_LSHIFT, VK_RSHIFT),
        (VK_LWIN, VK_RWIN),
    ];

    struct State {
        runtime: Arc<Runtime>,
        keyboard_hook: HHOOK,
        refresh_timer: usize,
        remote_window: HWND,
        modifiers: [[bool; 2]; 4],
        letters: LetterKeys,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }
    static THREAD_ID: AtomicU32 = AtomicU32::new(0);

    pub fn start(runtime: Arc<Runtime>) {
        std::thread::spawn(move || unsafe {
            let mut message = MSG::default();
            // Initialize the thread's message queue before publishing its ID.
            PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
            THREAD_ID.store(GetCurrentThreadId(), Ordering::Release);
            let mut state = State {
                runtime,
                keyboard_hook: null_mut(),
                refresh_timer: 0,
                remote_window: null_mut(),
                modifiers: MODIFIER_KEYS.map(|(left, right)| {
                    [
                        GetAsyncKeyState(i32::from(left)) < 0,
                        GetAsyncKeyState(i32::from(right)) < 0,
                    ]
                }),
                letters: LetterKeys::default(),
            };
            for letter in b'A'..=b'Z' {
                if GetAsyncKeyState(i32::from(letter)) < 0 {
                    state.letters.press(letter, || false);
                }
            }
            state.refresh_keyboard_hook();
            STATE.with(|slot| *slot.borrow_mut() = Some(state));
            let focus_hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(foreground_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if focus_hook.is_null() {
                crate::diagnostics::record(
                    "remote-shortcuts.unavailable",
                    "Windows foreground hook could not be installed",
                );
            } else {
                with_state(State::refresh_foreground);
                while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                    if message.message == WM_TIMER {
                        with_state(|state| {
                            if message.wParam == state.refresh_timer {
                                KillTimer(null_mut(), state.refresh_timer);
                                state.refresh_timer = 0;
                                if GetForegroundWindow() == state.remote_window {
                                    state.refresh_keyboard_hook();
                                }
                            }
                        });
                    }
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                UnhookWinEvent(focus_hook);
            }
            STATE.with(|slot| drop(slot.borrow_mut().take()));
            THREAD_ID.store(0, Ordering::Release);
        });
    }

    pub fn stop() {
        let thread = THREAD_ID.load(Ordering::Acquire);
        if thread != 0 {
            unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) };
        }
    }

    impl State {
        fn refresh_foreground(&mut self) {
            let window = unsafe { GetForegroundWindow() };
            if !self.remote_window.is_null() && self.remote_window == window {
                return;
            }
            self.remote_window = null_mut();
            if self.refresh_timer != 0 {
                unsafe { KillTimer(null_mut(), self.refresh_timer) };
                self.refresh_timer = 0;
            }
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(window, &mut pid) };
            if pid == 0
                || !platform::process_path(pid)
                    .as_deref()
                    .is_some_and(is_uu_remote)
            {
                return;
            }
            self.remote_window = window;
            self.refresh_keyboard_hook();
            // Hooks run newest first. Refresh once after UU has handled focus.
            self.refresh_timer = unsafe { SetTimer(null_mut(), 0, 150, None) };
        }

        fn refresh_keyboard_hook(&mut self) {
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(keyboard_event),
                    GetModuleHandleW(null_mut()),
                    0,
                )
            };
            if hook.is_null() {
                crate::diagnostics::record(
                    "remote-shortcuts.unavailable",
                    "Windows keyboard hook could not be installed",
                );
                return;
            }
            if !self.keyboard_hook.is_null() {
                unsafe { UnhookWindowsHookEx(self.keyboard_hook) };
            }
            self.keyboard_hook = hook;
        }
    }

    impl Drop for State {
        fn drop(&mut self) {
            if self.refresh_timer != 0 {
                unsafe { KillTimer(null_mut(), self.refresh_timer) };
            }
            if !self.keyboard_hook.is_null() {
                unsafe { UnhookWindowsHookEx(self.keyboard_hook) };
            }
        }
    }

    fn with_state<T>(action: impl FnOnce(&mut State) -> T) -> Option<T> {
        STATE.with(|slot| slot.try_borrow_mut().ok()?.as_mut().map(action))
    }

    unsafe extern "system" fn foreground_changed(
        _hook: HWINEVENTHOOK,
        _event: u32,
        _window: HWND,
        _object: i32,
        _child: i32,
        _thread: u32,
        _timestamp: u32,
    ) {
        with_state(State::refresh_foreground);
    }

    unsafe extern "system" fn keyboard_event(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let pressed = match message as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
                WM_KEYUP | WM_SYSKEYUP => Some(false),
                _ => None,
            };
            if let Some(pressed) = pressed {
                let vk = unsafe { (*(data as *const KBDLLHOOKSTRUCT)).vkCode };
                if with_state(|state| route_key(state, vk, pressed)).unwrap_or(false) {
                    return 1;
                }
            }
        }
        unsafe { CallNextHookEx(null_mut(), code, message, data) }
    }

    fn route_key(state: &mut State, vk: u32, pressed: bool) -> bool {
        for (index, (left, right)) in MODIFIER_KEYS.iter().enumerate() {
            if vk == u32::from(*left) || vk == u32::from(*right) {
                state.modifiers[index][usize::from(vk == u32::from(*right))] = pressed;
                return false;
            }
        }
        if !(u32::from(b'A')..=u32::from(b'Z')).contains(&vk) {
            return false;
        }
        let letter = vk as u8;
        if !pressed {
            return state.letters.release(letter);
        }
        state.letters.press(letter, || {
            !state.remote_window.is_null()
                && unsafe { GetForegroundWindow() } == state.remote_window
                && capture_press(&state.runtime, state.modifiers, letter)
        })
    }

    fn capture_press(runtime: &Runtime, modifiers: [[bool; 2]; 4], letter: u8) -> bool {
        if runtime.changing.load(Ordering::SeqCst) || runtime.settings.is_dirty() {
            return false;
        }
        let Ok(data) = runtime.data.try_lock() else {
            return false;
        };
        if data.paused
            || !matches_registered(&data.config.prefix, &data.registered, modifiers, letter)
        {
            return false;
        }
        let Some(entry) = data
            .config
            .apps
            .iter()
            .find(|entry| entry.letter.as_bytes() == [letter])
        else {
            return false;
        };
        runtime::queue_hotkey(runtime, entry.id.clone(), true);
        crate::diagnostics::record("remote-shortcuts.capture", "client=uu platform=windows");
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_uu_remote_window_process() {
        assert!(is_uu_remote(
            r"C:\Program Files\NetEase\GameViewer\GAMEVIEWER.EXE"
        ));
        assert!(is_uu_remote(r"D:\Apps\GameViewer\GameViewerServer.exe"));
        assert!(!is_uu_remote(
            r"C:\Program Files\GameViewer.exe\notepad.exe"
        ));
        assert!(!is_uu_remote("OtherGameViewer.exe"));
    }

    #[test]
    fn captures_repeats_and_the_matching_release_after_focus_changes() {
        let mut keys = LetterKeys::default();
        assert!(keys.press(b'A', || true));
        assert!(keys.press(b'A', || panic!("repeat dispatched another switch")));
        assert!(keys.release(b'A'));
        assert!(!keys.release(b'A'));
        assert!(keys.press(b'A', || true));
    }

    #[test]
    fn uncaptured_key_stays_passthrough_until_released() {
        let mut keys = LetterKeys::default();
        assert!(!keys.press(b'B', || false));
        assert!(!keys.press(b'B', || panic!("repeat captured without first press")));
        assert!(!keys.release(b'B'));
        assert!(keys.press(b'B', || true));
    }

    #[test]
    fn only_exact_registered_chords_can_be_captured() {
        let prefix = ["Alt".to_owned(), "Control".to_owned()];
        let registered = ["Alt+Control+KeyA".to_owned()];
        let exact = [[true, false], [false, true], [false; 2], [false; 2]];
        assert!(matches_registered(&prefix, &registered, exact, b'A'));
        assert!(!matches_registered(&prefix, &registered, exact, b'B'));
        let mut modifiers = exact;
        modifiers[2][0] = true;
        assert!(!matches_registered(&prefix, &registered, modifiers, b'A'));
        assert!(!matches_registered(
            &prefix,
            &registered,
            [[false; 2]; 4],
            b'A'
        ));
    }
}
