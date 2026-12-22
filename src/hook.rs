//! Provides a low-level implementation of a keyboard hook
//! using the Windows API. It captures keyboard events such as key presses
//! and releases, tracks the state of modifier keys, and communicates events
//! via channels to the rest of the application.

use std::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    thread,
};

use windows::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
            KEYEVENTF_KEYUP, VIRTUAL_KEY,
        },
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
            TranslateMessage, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
            WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

use crate::{
    error::{Result, WHKError},
    events::{KeyAction, KeyboardInputEvent},
    is_stealing_mode, log_on_dev,
    manager::HotkeyManager,
    state::KeyboardState,
    VKey,
};

/// Unassigned Virtual Key code used to suppress Windows Key events.
const SILENT_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);
/// Tag identifying `SILENT_KEY` events injected by this crate so external `0xE8`
/// mask keys (e.g. AutoHotkey `#MenuMaskKey vkE8`) are still observed.
const SILENT_KEY_EXTRA_INFO: usize = 0x5748_4B53;

static STARTED: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// Per-thread keyboard state — only accessed from the hook thread.
    static KEYBOARD_STATE: RefCell<KeyboardState> = {
        let mut s = KeyboardState::new();
        s.request_syncronization();
        RefCell::new(s)
    };
    /// Mirrors `win32k`'s Start Menu latch (`gfsModOnlyCandidate == MOD_WIN`).
    static NATIVE_START_MENU: RefCell<NativeStartMenuLatch> =
        RefCell::new(NativeStartMenuLatch::default());
}

/// Starts the keyboard hook thread and returns its join handle.
pub fn start() -> Result<thread::JoinHandle<()>> {
    if STARTED.load(Ordering::Relaxed) {
        return Err(WHKError::AlreadyStarted);
    }

    let (tx, rx) = crossbeam_channel::unbounded::<bool>();
    let handle = thread::spawn(move || unsafe {
        let Ok(_keyborad_handle) =
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0)
        else {
            tx.send(false).unwrap();
            return;
        };

        tx.send(true).unwrap();
        HOOK_THREAD_ID.store(GetCurrentThreadId(), Ordering::Relaxed);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    if rx.recv()? {
        STARTED.store(true, Ordering::Relaxed);
        Ok(handle)
    } else {
        Err(WHKError::StartupFailed)
    }
}

pub fn stop() {
    let thread_id = HOOK_THREAD_ID.load(Ordering::Relaxed);
    if !STARTED.load(Ordering::Relaxed) || thread_id == 0 {
        return;
    }
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM::default(), LPARAM::default());
    }
}

/// Hook procedure for handling keyboard events.
/// https://learn.microsoft.com/en-us/windows/win32/winmsg/lowlevelkeyboardproc
unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let next = || CallNextHookEx(None, code, wparam, lparam);
    if code < 0 {
        return next();
    }

    let event_type = wparam.0 as u32;
    let Some(event_data) = (lparam.0 as *const KBDLLHOOKSTRUCT).as_ref() else {
        return next();
    };

    let vk_code = event_data.vkCode as u16;
    if vk_code == SILENT_KEY.0 && event_data.dwExtraInfo == SILENT_KEY_EXTRA_INFO {
        return next();
    }

    let key = VKey::from_vk_code(vk_code);
    match event_type {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let state = KEYBOARD_STATE.with(|cell| {
                let mut state = cell.borrow_mut();
                state.keydown(vk_code);
                state.clone()
            });
            log_on_dev!("{state:?}");

            let action = HotkeyManager::process_keyboard_event(KeyboardInputEvent::KeyDown {
                key,
                state: state.clone(),
            });

            let blocked = action == KeyAction::Block;
            let suppress =
                NATIVE_START_MENU.with(|cell| cell.borrow_mut().on_keydown(key, &state, blocked));
            if suppress {
                send_silent_key();
            }
            if blocked {
                return LRESULT(1);
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            let (was_pressed, state) = KEYBOARD_STATE.with(|cell| {
                let mut state = cell.borrow_mut();
                let was_pressed = state.pressing.contains(&key);
                state.keyup(vk_code);
                (was_pressed, state.clone())
            });
            log_on_dev!("{state:?}");

            let action =
                HotkeyManager::process_keyboard_event(KeyboardInputEvent::KeyUp { key, state });

            // we can't block key up events as this can cause issues on applications with inifinite key down states
            let owns_win_keyup =
                !is_stealing_mode() && HotkeyManager::current().has_win_keyup_hotkey();
            let suppress = NATIVE_START_MENU.with(|cell| {
                cell.borrow_mut().on_keyup(
                    key,
                    was_pressed,
                    action == KeyAction::Block,
                    owns_win_keyup,
                )
            });
            if suppress {
                // sending silent key will cause the windows keyup event to be ignored
                send_silent_key();
            }
        }
        _ => {}
    };

    next()
}

/// Sends a keydown and keyup event for Unassigned Virtual Key 0xE8.
unsafe fn send_silent_key() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: SILENT_KEY,
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: SILENT_KEY_EXTRA_INFO,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: SILENT_KEY,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: SILENT_KEY_EXTRA_INFO,
                },
            },
        },
    ];
    SendInput(&inputs, size_of::<INPUT>() as i32);
}

/// Mirrors `win32k`'s Start Menu latch (`gfsModOnlyCandidate == MOD_WIN`) so stray
/// native Start Menu activations (e.g. `Space` held before tapping `Win`) are masked
/// when a `Win` OnKeyUp hotkey owns the Start Menu key.
#[derive(Default)]
struct NativeStartMenuLatch {
    armed: bool,
}

impl NativeStartMenuLatch {
    fn on_keydown(&mut self, key: VKey, state: &KeyboardState, blocked: bool) -> bool {
        if blocked {
            let was_armed = std::mem::replace(&mut self.armed, false);
            return state.is_win_pressed() || was_armed;
        }
        self.armed = key.is_windows_key()
            && !state.is_shift_pressed()
            && !state.is_control_pressed()
            && !state.is_menu_pressed();
        false
    }

    fn on_keyup(
        &mut self,
        key: VKey,
        was_pressed: bool,
        blocked: bool,
        owns_win_keyup: bool,
    ) -> bool {
        if key.is_windows_key() {
            let was_armed = std::mem::replace(&mut self.armed, false);
            return blocked || (was_armed && owns_win_keyup);
        }
        if key.is_modifier_key() || !was_pressed {
            self.armed = false;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_then_win_suppresses_native_start_menu_only_when_win_keyup_is_owned() {
        for owns_win in [true, false] {
            for release_space_first in [false, true] {
                let mut state = KeyboardState::new();
                let mut latch = NativeStartMenuLatch::default();

                state.keydown(VKey::Space);
                assert!(!latch.on_keydown(VKey::Space, &state, false));
                state.keydown(VKey::LWin);
                assert!(!latch.on_keydown(VKey::LWin, &state, false));

                if release_space_first {
                    state.keyup(VKey::Space);
                    assert!(!latch.on_keyup(VKey::Space, true, false, owns_win));
                }

                state.keyup(VKey::LWin);
                assert_eq!(latch.on_keyup(VKey::LWin, true, false, owns_win), owns_win);
            }
        }
    }

    #[test]
    fn orphan_mask_keyup_and_other_modifiers_disarm_native_start_menu() {
        // PowerToys Win+Space: 0xFF keyup disarms latch
        let mut state = KeyboardState::new();
        let mut latch = NativeStartMenuLatch::default();
        state.keydown(VKey::LWin);
        latch.on_keydown(VKey::LWin, &state, false);
        state.keyup(VKey::None);
        assert!(!latch.on_keyup(VKey::None, false, false, true));
        state.keyup(VKey::LWin);
        assert!(!latch.on_keyup(VKey::LWin, true, false, true));

        // Ctrl+Win never arms native start menu
        state.clear();
        state.keydown(VKey::LControl);
        latch.on_keydown(VKey::LControl, &state, false);
        state.keydown(VKey::LWin);
        latch.on_keydown(VKey::LWin, &state, false);
        state.keyup(VKey::LWin);
        assert!(!latch.on_keyup(VKey::LWin, true, false, true));
    }
}
