//! A quit the system asks for (on macOS: Dock › Quit, the app switcher's
//! Quit, a logout, a restart or a shutdown) goes through the app's own quit:
//! the same unsaved-work question as ⌘Q (Save, Don't Save or Cancel), and
//! the system is told the answer once the person has given it.
//!
//! AppKit asks the application delegate's `applicationShouldTerminate:`
//! before it ends the app; winit 0.30's delegate has no such method, so
//! AppKit ended the app at once and unsaved work went only to the recovery
//! snapshot. [`install`] adds the method to the delegate's class, as
//! [`crate::open_documents`] adds `application:openURLs:`. The method
//! answers "later" (`NSTerminateLater`) and queues the request; the UI
//! takes it ([`take_request`]), asks the file workflow to close as ⌘Q does,
//! and [`Pending::follow`] says, frame by frame, when the person's answer
//! is known: the app closes (the system may end it), or the quit stopped
//! (Cancel, or a save that did not complete), and the system keeps the app
//! running and, for a logout, stops the logout. A quit the app has already
//! decided on (the window is closing) is answered "now".
//!
//! Adding a method to another crate's Objective-C class has no safe API,
//! hence this module's `unsafe_code` allowance, used only by the macOS
//! part; the request queue and the state machine are safe, build everywhere
//! and are tested everywhere.
#![allow(unsafe_code)]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The system asked to quit and the UI has not taken the request yet.
static REQUESTED: AtomicBool = AtomicBool::new(false);
/// The app is closing with the person's answer (or nothing unsaved): a
/// system quit from now on is answered at once.
static CLOSING: AtomicBool = AtomicBool::new(false);
/// The UI to wake when the system asks (unset until the window exists; the
/// first frame takes the request).
static UI: OnceLock<egui::Context> = OnceLock::new();

/// Wake `ctx` when the system asks to quit.
pub fn set_ui(ctx: &egui::Context) {
    // Set once; a second call would hand over the same context.
    let _ = UI.set(ctx.clone());
}

/// Whether the system asked to quit since the last call.
pub fn take_request() -> bool {
    REQUESTED.swap(false, Ordering::SeqCst)
}

/// The app is closing: the person answered, or nothing was unsaved.
pub fn closing() {
    CLOSING.store(true, Ordering::SeqCst);
}

/// What the system's question is answered with when it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// The app is already closing: end it now.
    Now,
    /// The person is asked; the answer follows ([`Pending::follow`]).
    Later,
}

/// The system asks to quit: queued for the UI, which is woken, unless the
/// app is closing already.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn ask() -> Reply {
    if CLOSING.load(Ordering::SeqCst) {
        return Reply::Now;
    }
    REQUESTED.store(true, Ordering::SeqCst);
    if let Some(ctx) = UI.get() {
        ctx.request_repaint();
    }
    Reply::Later
}

/// Where the app's own quit stands, as the file workflow tells it
/// ([`crate::file_ui::FileUi::quitting`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quitting {
    /// The quit goes on: the unsaved-work question is open, or the save it
    /// led to, or the recovery copy's removal before the window closes.
    Asking,
    /// The window closes: the person answered Save (and it saved) or Don't
    /// Save, or nothing was unsaved.
    Closed,
    /// No quit goes on: the person cancelled, a save did not complete, or
    /// the quit could not start (another question was open).
    No,
}

/// A system quit waiting for the person's answer.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pending {
    asked: bool,
}

impl Pending {
    /// The system asked: whether to start the app's own quit now (once per
    /// question, however often the system repeats it).
    pub fn asked(&mut self) -> bool {
        !std::mem::replace(&mut self.asked, true)
    }

    /// After the file workflow's frame: the answer for the system, once it
    /// is known (`true`: end the app; `false`: keep it running).
    pub fn follow(&mut self, quitting: Quitting) -> Option<bool> {
        if !self.asked {
            return None;
        }
        let answer = match quitting {
            Quitting::Asking => return None,
            Quitting::Closed => true,
            Quitting::No => false,
        };
        self.asked = false;
        Some(answer)
    }
}

/// Tell the system the person's answer to its quit.
pub fn reply(terminate: bool) {
    #[cfg(target_os = "macos")]
    native::reply(terminate);
    #[cfg(not(target_os = "macos"))]
    let _ = terminate;
}

#[cfg(target_os = "macos")]
pub use native::install;

#[cfg(target_os = "macos")]
mod native {
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2::MainThreadMarker;
    use objc2::runtime::{AnyObject, Imp, Sel};
    use objc2::sel;
    use objc2_app_kit::{
        NSApplication, NSApplicationTerminateReply, NSApplicationWillFinishLaunchingNotification,
    };
    use objc2_foundation::{NSNotification, NSNotificationCenter};

    /// Ask about unsaved work when the system quits the app, from now on.
    /// Call before the event loop runs.
    pub fn install() {
        let block = RcBlock::new(|_: NonNull<NSNotification>| add_should_terminate_method());
        // SAFETY: the name is AppKit's notification constant; no object or queue filter, so the
        // block runs on the posting thread (AppKit posts it on the main thread). The block
        // captures nothing, so it is sendable. The notification center keeps the registration
        // (and the block) for the life of the app.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NSApplicationWillFinishLaunchingNotification),
                None,
                None,
                &block,
            );
        }
    }

    /// `applicationShouldTerminate:` on the application delegate's class.
    fn add_should_terminate_method() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(delegate) = NSApplication::sharedApplication(mtm).delegate() else {
            eprintln!(
                "sparksmith: no application delegate; a system quit won't ask about unsaved work"
            );
            return;
        };
        let class = AsRef::<AnyObject>::as_ref(&*delegate).class();
        let handler: extern "C-unwind" fn(
            &AnyObject,
            Sel,
            &AnyObject,
        ) -> NSApplicationTerminateReply = should_terminate;
        // SAFETY: `Imp` is the untyped form of a method implementation; the Objective-C runtime
        // calls it with the arguments the type encoding declares, which match
        // `should_terminate`: an `NSUInteger` return (`Q`, `NSApplicationTerminateReply` is
        // `NSUInteger` on the 64-bit targets the app ships), the receiver (`@`), the selector
        // (`:`) and the application (`@`).
        let added = unsafe {
            let imp = std::mem::transmute::<
                extern "C-unwind" fn(&AnyObject, Sel, &AnyObject) -> NSApplicationTerminateReply,
                Imp,
            >(handler);
            objc2::ffi::class_addMethod(
                std::ptr::from_ref(class).cast_mut(),
                sel!(applicationShouldTerminate:),
                imp,
                c"Q@:@".as_ptr(),
            )
        };
        if !added.as_bool() {
            eprintln!("sparksmith: the application delegate already answers a system quit");
        }
    }

    /// AppKit calls this; a panic stops here instead of unwinding through AppKit's frames, and
    /// the app then ends as it did before (the recovery snapshot keeps unsaved work).
    pub(super) extern "C-unwind" fn should_terminate(
        _delegate: &AnyObject,
        _cmd: Sel,
        _app: &AnyObject,
    ) -> NSApplicationTerminateReply {
        match std::panic::catch_unwind(super::ask) {
            Ok(super::Reply::Later) => NSApplicationTerminateReply::TerminateLater,
            Ok(super::Reply::Now) => NSApplicationTerminateReply::TerminateNow,
            Err(_) => {
                eprintln!(
                    "sparksmith: a system quit could not be asked about after an internal error"
                );
                NSApplicationTerminateReply::TerminateNow
            }
        }
    }

    /// Answer the "later" given to AppKit. The UI runs on the main thread, as AppKit requires.
    pub(super) fn reply(terminate: bool) {
        let Some(mtm) = MainThreadMarker::new() else {
            eprintln!(
                "sparksmith: a system quit's answer came off the main thread and was not sent"
            );
            return;
        };
        NSApplication::sharedApplication(mtm).replyToApplicationShouldTerminate(terminate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, PoisonError};

    /// The request flags are global; tests that set them take turns.
    static FLAGS: Mutex<()> = Mutex::new(());

    /// Save or Don't Save: the system is told to end the app once the window closes, and not
    /// before, however many frames the question and the save take.
    #[test]
    fn a_system_quit_ends_once_the_person_answers_and_the_window_closes() {
        let mut pending = Pending::default();
        assert!(pending.asked(), "the app's own quit starts");
        for _ in 0..3 {
            assert_eq!(pending.follow(Quitting::Asking), None);
        }
        assert_eq!(pending.follow(Quitting::Closed), Some(true));
        assert_eq!(pending, Pending::default(), "nothing waits");
        assert_eq!(pending.follow(Quitting::Closed), None, "answered once");
    }

    /// Cancel, a save that failed, or a quit that could not start: the system is told to keep
    /// the app running (a logout stops), once.
    #[test]
    fn a_cancelled_quit_keeps_the_app_running() {
        let mut pending = Pending::default();
        assert!(pending.asked());
        assert_eq!(pending.follow(Quitting::Asking), None);
        assert_eq!(pending.follow(Quitting::No), Some(false));
        assert_eq!(pending.follow(Quitting::No), None);
        // The next system quit asks again.
        assert!(pending.asked());
        assert_eq!(pending.follow(Quitting::No), Some(false));
    }

    /// The system repeating its question while the person is asked starts no second quit.
    #[test]
    fn a_repeated_question_starts_one_quit() {
        let mut pending = Pending::default();
        assert!(pending.asked());
        assert!(!pending.asked());
        assert_eq!(pending.follow(Quitting::Closed), Some(true));
    }

    /// Without a system quit, the app's own quits and cancels tell the system nothing.
    #[test]
    fn the_apps_own_quit_tells_the_system_nothing() {
        let mut pending = Pending::default();
        for quitting in [Quitting::Asking, Quitting::Closed, Quitting::No] {
            assert_eq!(pending.follow(quitting), None);
        }
    }

    /// The system's question is queued for the UI and answered later; once the app is closing
    /// it is answered now and not queued.
    #[test]
    fn the_question_waits_for_the_ui_until_the_app_is_closing() {
        let _turn = FLAGS.lock().unwrap_or_else(PoisonError::into_inner);
        CLOSING.store(false, Ordering::SeqCst);
        take_request();
        assert_eq!(ask(), Reply::Later);
        assert!(take_request());
        assert!(!take_request(), "taken once");
        closing();
        assert_eq!(ask(), Reply::Now);
        assert!(!take_request());
        CLOSING.store(false, Ordering::SeqCst);
    }
}
