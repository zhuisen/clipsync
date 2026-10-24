//! Auto-paste: remember which app the user was in when the panel opened, and after they pick an
//! item, give focus back to that app and send the paste shortcut (⌘V / Ctrl+V). Opt-in.
//! macOS needs the Accessibility permission to post key events; without it `paste_into_target`
//! asks for it once (system prompt) and returns an error, and the item stays on the clipboard.
use std::sync::Mutex;
use std::time::Duration;

/// The app to paste into: a pid on macOS, a window handle on Windows.
static TARGET: Mutex<Option<isize>> = Mutex::new(None);

/// Call just before the panel takes focus. Our own windows are never a target.
pub fn remember_target() {
    let t = imp::frontmost();
    if let Ok(mut g) = TARGET.lock() {
        *g = t;
    }
}

/// True when key events can be posted (macOS: Accessibility granted; asks once if `prompt`).
pub fn can_paste(prompt: bool) -> bool {
    imp::trusted(prompt)
}

/// Give focus back to the remembered app and send the paste shortcut. Call after the panel
/// started hiding; blocks ~200ms, so run it off the UI thread.
pub fn paste_into_target() -> Result<(), String> {
    if !imp::trusted(false) {
        return Err("需要「辅助功能」权限才能自动粘贴".into());
    }
    let target = TARGET.lock().ok().and_then(|g| *g).ok_or("不知道要粘贴到哪个应用")?;
    std::thread::sleep(Duration::from_millis(120)); // let the panel finish hiding
    imp::activate(target)?;
    std::thread::sleep(Duration::from_millis(80)); // let the target take keyboard focus
    imp::send_paste()
}

#[cfg(target_os = "macos")]
mod imp {
    use objc::runtime::Object;
    use objc::{class, msg_send, sel, sel_impl};
    use std::ffi::c_void;
    type Id = *mut Object;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        static kAXTrustedCheckOptionPrompt: *const c_void;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
        fn CGEventSourceCreate(state: i32) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(src: *mut c_void, key: u16, down: bool) -> *mut c_void;
        fn CGEventSetFlags(ev: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, ev: *mut c_void);
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(p: *const c_void);
    }

    const KVK_ANSI_V: u16 = 9;
    const FLAG_COMMAND: u64 = 0x0010_0000;
    const HID_EVENT_TAP: u32 = 0;
    const SOURCE_HID_SYSTEM_STATE: i32 = 1;

    pub fn frontmost() -> Option<isize> {
        unsafe {
            let ws: Id = msg_send![class!(NSWorkspace), sharedWorkspace];
            let app: Id = msg_send![ws, frontmostApplication];
            if app.is_null() {
                return None;
            }
            let pid: i32 = msg_send![app, processIdentifier];
            (pid > 0 && pid as u32 != std::process::id()).then_some(pid as isize)
        }
    }

    pub fn trusted(prompt: bool) -> bool {
        unsafe {
            if !prompt {
                return AXIsProcessTrustedWithOptions(std::ptr::null());
            }
            let yes: Id = msg_send![class!(NSNumber), numberWithBool: true];
            let key = kAXTrustedCheckOptionPrompt as Id;
            let opts: Id = msg_send![class!(NSDictionary), dictionaryWithObject: yes forKey: key];
            AXIsProcessTrustedWithOptions(opts as *const c_void)
        }
    }

    pub fn activate(pid: isize) -> Result<(), String> {
        unsafe {
            let app: Id = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid as i32];
            if app.is_null() {
                return Err("原来的应用已经退出".into());
            }
            let ok: bool = msg_send![app, activateWithOptions: 2usize]; // ignoring other apps
            if ok { Ok(()) } else { Err("无法切回原来的应用".into()) }
        }
    }

    pub fn send_paste() -> Result<(), String> {
        unsafe {
            let src = CGEventSourceCreate(SOURCE_HID_SYSTEM_STATE);
            for down in [true, false] {
                let ev = CGEventCreateKeyboardEvent(src, KVK_ANSI_V, down);
                if ev.is_null() {
                    if !src.is_null() {
                        CFRelease(src);
                    }
                    return Err("无法生成按键事件".into());
                }
                CGEventSetFlags(ev, FLAG_COMMAND);
                CGEventPost(HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
            if !src.is_null() {
                CFRelease(src);
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use ::windows::Win32::Foundation::HWND;
    use ::windows::Win32::System::Threading::GetCurrentProcessId;
    use ::windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL,
    };
    use ::windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SetForegroundWindow};

    pub fn frontmost() -> Option<isize> {
        unsafe {
            let h = GetForegroundWindow();
            if h.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            (pid != GetCurrentProcessId()).then_some(h.0 as isize)
        }
    }

    pub fn trusted(_prompt: bool) -> bool {
        true
    }

    pub fn activate(h: isize) -> Result<(), String> {
        unsafe {
            let h = HWND(h as *mut _);
            if !IsWindow(h).as_bool() {
                return Err("原来的窗口已经关闭".into());
            }
            if SetForegroundWindow(h).as_bool() { Ok(()) } else { Err("无法切回原来的窗口".into()) }
        }
    }

    fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, time: 0, dwExtraInfo: 0 },
            },
        }
    }

    pub fn send_paste() -> Result<(), String> {
        let v = VIRTUAL_KEY(b'V' as u16);
        let inputs = [key(VK_CONTROL, false), key(v, false), key(v, true), key(VK_CONTROL, true)];
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize == inputs.len() { Ok(()) } else { Err("按键被系统拦截（目标窗口权限更高？）".into()) }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    pub fn frontmost() -> Option<isize> {
        None
    }
    pub fn trusted(_prompt: bool) -> bool {
        false
    }
    pub fn activate(_t: isize) -> Result<(), String> {
        Err("此平台不支持自动粘贴".into())
    }
    pub fn send_paste() -> Result<(), String> {
        Err("此平台不支持自动粘贴".into())
    }
}
