//! Drags that carry a promise of a file rather than the file itself: an email from Mail, a
//! photo from Photos. gpui's window takes only real paths, so it turns these away. Here its
//! window also takes promises while a session is in front: on the drop each promised file is
//! written into a new folder of its own under the temporary folder, and once every file of
//! that drop is written their paths wait in `DROPPED` until Root's tick puts them at the
//! prompt of the session they were dropped on, the same as files let go over the terminal.

use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{class, msg_send, sel};

/// Drops whose files are all written: the session's tab id, then the paths of that one drop.
pub static DROPPED: Mutex<Vec<(usize, Vec<PathBuf>)>> = Mutex::new(Vec::new());

/// The tab in front, plus one; 0 when no session is open. Root's tick keeps it current, and a
/// promise drag is taken only while it is not 0.
pub static FRONT: AtomicUsize = AtomicUsize::new(0);

type DragFn = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize;
type PerformFn = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> Bool;

static mut ENTERED: Option<DragFn> = None;
static mut UPDATED: Option<DragFn> = None;
static mut PERFORM: Option<PerformFn> = None;
static INSTALL: Once = Once::new();

const COPY: usize = 1; // NSDragOperationCopy

/// Once, on the main thread after the first window is up: the window class answers promise
/// drags too, and every window open now registers for them.
pub fn install() {
    INSTALL.call_once(|| unsafe {
        let Some(window) = AnyClass::get(c"GPUIWindow") else { return };
        let swap = |name: Sel, ours: Imp| window.instance_method(name).map(|m| m.set_implementation(ours));
        let entered = swap(sel!(draggingEntered:), std::mem::transmute(entered as DragFn));
        let updated = swap(sel!(draggingUpdated:), std::mem::transmute(updated as DragFn));
        let perform = swap(sel!(performDragOperation:), std::mem::transmute(perform as PerformFn));
        ENTERED = entered.map(|imp| std::mem::transmute(imp));
        UPDATED = updated.map(|imp| std::mem::transmute(imp));
        PERFORM = perform.map(|imp| std::mem::transmute(imp));

        // gpui registered the window for plain file names only; ask again for both.
        let promises: *mut AnyObject = msg_send![class!(NSFilePromiseReceiver), readableDraggedTypes];
        let types: *mut AnyObject = msg_send![promises, arrayByAddingObject: text("NSFilenamesPboardType")];
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![app, windows];
        let count: usize = msg_send![windows, count];
        for i in 0..count {
            let w: *mut AnyObject = msg_send![windows, objectAtIndex: i];
            let ours: Bool = msg_send![w, isKindOfClass: window];
            if ours.as_bool() {
                let () = msg_send![w, registerForDraggedTypes: types];
            }
        }
        eprintln!("terminal-beta: email and other promised-file drops are taken");
    });
}

/// The receiver class, passed where an object is expected.
fn receiver_class() -> *mut AnyObject {
    class!(NSFilePromiseReceiver) as *const AnyClass as *mut AnyObject
}

unsafe fn text(s: &str) -> *mut AnyObject {
    let s = CString::new(s).unwrap_or_default();
    unsafe { msg_send![class!(NSString), stringWithUTF8String: s.as_ptr()] }
}

/// A drag with promises and no real file in it. A drag with a real file stays gpui's.
unsafe fn promised(info: *mut AnyObject) -> Option<*mut AnyObject> {
    unsafe {
        let board: *mut AnyObject = msg_send![info, draggingPasteboard];
        if board.is_null() {
            return None;
        }
        let files: *mut AnyObject = msg_send![board, propertyListForType: text("NSFilenamesPboardType")];
        if !files.is_null() {
            return None;
        }
        let kinds: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: receiver_class()];
        let none: *mut AnyObject = std::ptr::null_mut();
        let readable: Bool = msg_send![board, canReadObjectForClasses: kinds, options: none];
        readable.as_bool().then_some(board)
    }
}

/// Copy while a session is in front to take it, else no drop: nothing would receive it.
fn answer() -> usize {
    if FRONT.load(Ordering::Relaxed) == 0 { 0 } else { COPY }
}

unsafe extern "C-unwind" fn entered(this: *mut AnyObject, sel: Sel, info: *mut AnyObject) -> usize {
    unsafe {
        if promised(info).is_some() {
            return answer();
        }
        ENTERED.map_or(0, |gpui| gpui(this, sel, info))
    }
}

unsafe extern "C-unwind" fn updated(this: *mut AnyObject, sel: Sel, info: *mut AnyObject) -> usize {
    unsafe {
        if promised(info).is_some() {
            return answer();
        }
        UPDATED.map_or(0, |gpui| gpui(this, sel, info))
    }
}

unsafe extern "C-unwind" fn perform(this: *mut AnyObject, sel: Sel, info: *mut AnyObject) -> Bool {
    unsafe {
        let Some(board) = promised(info) else {
            return PERFORM.map_or(Bool::NO, |gpui| gpui(this, sel, info));
        };
        let kinds: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: receiver_class()];
        let none: *mut AnyObject = std::ptr::null_mut();
        let receivers: *mut AnyObject = msg_send![board, readObjectsForClasses: kinds, options: none];
        let count: usize = if receivers.is_null() { 0 } else { msg_send![receivers, count] };
        let front = FRONT.load(Ordering::Relaxed);
        if count == 0 || front == 0 {
            return Bool::NO;
        }
        // One file per promised type; the reader answers once for each, written or failed.
        let files: usize = (0..count)
            .map(|i| {
                let receiver: *mut AnyObject = msg_send![receivers, objectAtIndex: i];
                let types: *mut AnyObject = msg_send![receiver, fileTypes];
                if types.is_null() { 1 } else { msg_send![types, count] }
            })
            .map(|n: usize| n.max(1))
            .sum();
        // The drop's paths go together, once all are written: typed as one line, with spaces.
        let batch = Arc::new(Mutex::new((files, Vec::new())));
        // A folder per drop: two emails with the same subject never overwrite each other.
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let folder = std::env::temp_dir().join("terminal-beta-drops").join(stamp.to_string());
        if std::fs::create_dir_all(&folder).is_err() {
            return Bool::NO;
        }
        let url: *mut AnyObject =
            msg_send![class!(NSURL), fileURLWithPath: text(&folder.to_string_lossy()), isDirectory: Bool::YES];
        let options: *mut AnyObject = msg_send![class!(NSDictionary), dictionary];
        let queue: *mut AnyObject = msg_send![class!(NSOperationQueue), mainQueue];
        for i in 0..count {
            let receiver: *mut AnyObject = msg_send![receivers, objectAtIndex: i];
            let batch = batch.clone();
            let reader = RcBlock::new(move |file: *mut AnyObject, error: *mut AnyObject| {
                let written = if error.is_null() && !file.is_null() {
                    let path: *mut AnyObject = msg_send![file, path];
                    let chars: *const std::ffi::c_char = msg_send![path, UTF8String];
                    (!chars.is_null()).then(|| PathBuf::from(CStr::from_ptr(chars).to_string_lossy().into_owned()))
                } else {
                    None
                };
                let Ok(mut batch) = batch.lock() else { return };
                batch.1.extend(written);
                batch.0 = batch.0.saturating_sub(1);
                if batch.0 == 0 && !batch.1.is_empty() {
                    let paths = std::mem::take(&mut batch.1);
                    if let Ok(mut dropped) = DROPPED.lock() {
                        dropped.push((front - 1, paths));
                    }
                }
            });
            let () = msg_send![receiver, receivePromisedFilesAtDestination: url, options: options,
                operationQueue: queue, reader: &*reader];
        }
        Bool::YES
    }
}
