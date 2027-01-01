//! Dock "reopen" support: lets a hidden window come back when the Dock icon is clicked.
//!
//! winit does not report `applicationShouldHandleReopen:`, and replacing its application
//! delegate makes it panic. So this adds that one method to winit's delegate class at
//! runtime. This is the only `unsafe` code in the project (see docs/DECISIONS.md).
#![allow(unsafe_code)]

use std::sync::OnceLock;

use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{class, msg_send, sel};

type Callback = Box<dyn Fn() + Send + Sync>;

static ON_REOPEN: OnceLock<Callback> = OnceLock::new();

/// Called by AppKit when the Dock icon of the running app is clicked.
extern "C" fn should_handle_reopen(
    _delegate: &AnyObject,
    _cmd: Sel,
    _app: &AnyObject,
    has_visible_windows: Bool,
) -> Bool {
    if !has_visible_windows.as_bool()
        && let Some(on_reopen) = ON_REOPEN.get()
    {
        on_reopen();
    }
    Bool::YES
}

/// Installs `on_reopen` as the Dock click handler. Call once, on the main thread, after
/// the event loop exists. Returns `false` if it could not be installed.
pub fn install_dock_reopen(on_reopen: Callback) -> bool {
    if ON_REOPEN.set(on_reopen).is_err() {
        return false;
    }

    // BOOL is encoded as `B` on Apple Silicon and `c` on Intel.
    let types = if cfg!(target_arch = "aarch64") {
        c"B@:@B"
    } else {
        c"c@:@c"
    };
    let method: extern "C" fn(&AnyObject, Sel, &AnyObject, Bool) -> Bool = should_handle_reopen;

    // SAFETY: this runs on the main thread during app creation. The delegate is checked
    // for null, and the function signature matches both the selector and `types`.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let delegate: *mut AnyObject = msg_send![app, delegate];
        let Some(delegate_ref) = delegate.as_ref() else {
            return false;
        };
        let class: *const AnyClass = delegate_ref.class();
        let added = objc2::ffi::class_addMethod(
            class.cast_mut().cast(),
            sel!(applicationShouldHandleReopen:hasVisibleWindows:).as_ptr(),
            Some(std::mem::transmute::<
                extern "C" fn(&AnyObject, Sel, &AnyObject, Bool) -> Bool,
                unsafe extern "C" fn(),
            >(method)),
            types.as_ptr(),
        );
        // AppKit may cache which methods the delegate has, so set it again.
        let _: () = msg_send![app, setDelegate: delegate];
        Bool::from_raw(added).as_bool()
    }
}
