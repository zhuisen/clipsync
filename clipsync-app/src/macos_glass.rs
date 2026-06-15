//! macOS "liquid glass": make the eframe window translucent and put a real
//! NSVisualEffectView (system blur) behind the egui content, with a transparent
//! full-size-content title bar. Called each frame until it finds the window.

use cocoa::base::{id, nil, NO, YES};
use cocoa::foundation::NSRect;
use objc::{class, msg_send, sel, sel_impl};

// NSVisualEffectMaterial::underWindowBackground
const MATERIAL_UNDER_WINDOW: i64 = 21;
// NSVisualEffectBlendingMode::behindWindow
const BLEND_BEHIND_WINDOW: i64 = 0;
// NSVisualEffectState::active
const STATE_ACTIVE: i64 = 1;
// NSWindowTitleVisibility::hidden
const TITLE_HIDDEN: i64 = 1;
// NSWindowStyleMask::fullSizeContentView
const FULL_SIZE_CONTENT: u64 = 1 << 15;
// NSView autoresizing width|height
const VIEW_WH_SIZABLE: u64 = 2 | 16;
// NSWindowOrderingMode::below
const ORDER_BELOW: i64 = -1;

/// Returns true once it has applied glass to a window (idempotent caller guards).
pub fn apply() -> bool {
    unsafe {
        let app: id = msg_send![class!(NSApplication), sharedApplication];
        if app == nil {
            return false;
        }
        let windows: id = msg_send![app, windows];
        let count: u64 = msg_send![windows, count];
        if count == 0 {
            return false;
        }
        let win: id = msg_send![windows, objectAtIndex: 0u64];
        if win == nil {
            return false;
        }

        // translucent, borderless-feeling window
        let _: () = msg_send![win, setOpaque: NO];
        let clear: id = msg_send![class!(NSColor), clearColor];
        let _: () = msg_send![win, setBackgroundColor: clear];
        let _: () = msg_send![win, setTitlebarAppearsTransparent: YES];
        let _: () = msg_send![win, setTitleVisibility: TITLE_HIDDEN];
        let _: () = msg_send![win, setMovableByWindowBackground: YES];
        let mask: u64 = msg_send![win, styleMask];
        let _: () = msg_send![win, setStyleMask: mask | FULL_SIZE_CONTENT];

        let content: id = msg_send![win, contentView];
        if content == nil {
            return true;
        }
        // eframe draws ON the contentView itself, so the blur must go BEHIND the
        // contentView (into its superview, below it), not as a subview on top.
        let superview: id = msg_send![content, superview];
        let frame: NSRect = msg_send![content, frame];

        let vev: id = msg_send![class!(NSVisualEffectView), alloc];
        let vev: id = msg_send![vev, initWithFrame: frame];
        let _: () = msg_send![vev, setMaterial: MATERIAL_UNDER_WINDOW];
        let _: () = msg_send![vev, setBlendingMode: BLEND_BEHIND_WINDOW];
        let _: () = msg_send![vev, setState: STATE_ACTIVE];
        let _: () = msg_send![vev, setAutoresizingMask: VIEW_WH_SIZABLE];
        let _: () = msg_send![vev, setWantsLayer: YES];

        if superview != nil {
            let _: () = msg_send![superview, addSubview: vev positioned: ORDER_BELOW relativeTo: content];
        } else {
            let _: () = msg_send![content, addSubview: vev positioned: ORDER_BELOW relativeTo: nil];
        }
        true
    }
}
