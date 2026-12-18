//! Safe native file and folder picker helpers for macOS, Linux, and Windows.
//!
//! On macOS, AppKit requires both synchronous `rfd::FileDialog` calls and the
//! construction of `rfd::AsyncFileDialog`'s future (`pick_file()`,
//! `save_file()`, `pick_folder()`) to run on the main/UI thread. Only the
//! returned `Future` is `Send` and safe to await on a background thread.
//!
//! Every entry point in this module therefore constructs the `rfd` future
//! synchronously on the caller's (UI) thread, then awaits it on a named
//! background thread carrying the active `standards` context and wakes egui
//! when the job completes.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver};

/// Which native dialog action to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DialogKind {
    PickFile,
    SaveFile,
    PickFolder,
}

/// A `Send` future for an already-started native dialog.
pub(crate) type DialogFuture =
    Pin<Box<dyn Future<Output = Option<rfd::FileHandle>> + Send>>;

fn parent_id() -> egui::Id {
    egui::Id::unique("sparksmith.file_picker.parent_dialog")
}

/// Record the main window handle on `ctx` so every subsequent file/folder
/// dialog attaches as a parented native sheet/modal.
pub(crate) fn set_parent(ctx: &egui::Context, cc: &eframe::CreationContext<'_>) {
    let template = rfd::AsyncFileDialog::new().set_parent(cc);
    ctx.data_mut(|data| data.insert_temp(parent_id(), template));
}

/// Return a fresh `rfd::AsyncFileDialog` pre-parented to `ctx`'s window when
/// one was registered, or an unparented dialog in headless/test contexts.
pub(crate) fn dialog(ctx: &egui::Context) -> rfd::AsyncFileDialog {
    ctx.data(|data| data.get_temp::<rfd::AsyncFileDialog>(parent_id()))
        .unwrap_or_default()
}

/// Return a fresh `rfd::AsyncFileDialog` pre-parented to `ctx`'s window when
/// `ctx` is `Some` and has a registered parent.
pub(crate) fn dialog_opt(ctx: Option<&egui::Context>) -> rfd::AsyncFileDialog {
    ctx.map(dialog).unwrap_or_default()
}

/// Construct the native dialog future on the calling (UI/main) thread.
///
/// MUST be called on the UI thread because macOS AppKit queries the main
/// window synchronously inside `rfd::AsyncFileDialog::pick_*` / `save_file`.
pub(crate) fn start_future(dialog: rfd::AsyncFileDialog, kind: DialogKind) -> DialogFuture {
    match kind {
        DialogKind::PickFile => Box::pin(dialog.pick_file()),
        DialogKind::SaveFile => Box::pin(dialog.save_file()),
        DialogKind::PickFolder => Box::pin(dialog.pick_folder()),
    }
}

/// Open a native file picker on the UI thread and await the picked path on a
/// named background thread.
pub(crate) fn pick_file(
    ctx: &egui::Context,
    dialog: rfd::AsyncFileDialog,
    thread_name: &str,
) -> std::io::Result<Receiver<Option<PathBuf>>> {
    spawn_pick(ctx, dialog, DialogKind::PickFile, thread_name)
}

/// Open a native save dialog on the UI thread and await the chosen path on a
/// named background thread.
pub(crate) fn save_file(
    ctx: &egui::Context,
    dialog: rfd::AsyncFileDialog,
    thread_name: &str,
) -> std::io::Result<Receiver<Option<PathBuf>>> {
    spawn_pick(ctx, dialog, DialogKind::SaveFile, thread_name)
}

/// Open a native folder picker on the UI thread and await the chosen path on a
/// named background thread.
pub(crate) fn pick_folder(
    ctx: &egui::Context,
    dialog: rfd::AsyncFileDialog,
    thread_name: &str,
) -> std::io::Result<Receiver<Option<PathBuf>>> {
    spawn_pick(ctx, dialog, DialogKind::PickFolder, thread_name)
}

/// Open a native file picker on the UI thread, then run `on_picked` on the
/// background worker (with `standards::carried`) and send its result back.
pub(crate) fn pick_file_then<T, F>(
    ctx: &egui::Context,
    dialog: rfd::AsyncFileDialog,
    thread_name: &str,
    on_picked: F,
) -> std::io::Result<Receiver<T>>
where
    T: Send + 'static,
    F: FnOnce(Option<PathBuf>) -> T + Send + 'static,
{
    spawn_pick_then(ctx, dialog, DialogKind::PickFile, thread_name, on_picked)
}

/// Open a native save dialog on the UI thread, then run `on_picked` on the
/// background worker (with `standards::carried`) and send its result back.
pub(crate) fn save_file_then<T, F>(
    ctx: &egui::Context,
    dialog: rfd::AsyncFileDialog,
    thread_name: &str,
    on_picked: F,
) -> std::io::Result<Receiver<T>>
where
    T: Send + 'static,
    F: FnOnce(Option<PathBuf>) -> T + Send + 'static,
{
    spawn_pick_then(ctx, dialog, DialogKind::SaveFile, thread_name, on_picked)
}

/// Open a native dialog of `kind` on the UI thread and await the chosen path
/// on a named background thread.
pub(crate) fn spawn_pick(
    ctx: &egui::Context,
    dialog: rfd::AsyncFileDialog,
    kind: DialogKind,
    thread_name: &str,
) -> std::io::Result<Receiver<Option<PathBuf>>> {
    spawn_pick_then(ctx, dialog, kind, thread_name, |picked| picked)
}

/// Open a native dialog of `kind` on the UI thread, then run `on_picked` on a
/// named background thread carrying the active `standards` context and send
/// its result back, waking `ctx` on completion.
pub(crate) fn spawn_pick_then<T, F>(
    ctx: &egui::Context,
    dialog: rfd::AsyncFileDialog,
    kind: DialogKind,
    thread_name: &str,
    on_picked: F,
) -> std::io::Result<Receiver<T>>
where
    T: Send + 'static,
    F: FnOnce(Option<PathBuf>) -> T + Send + 'static,
{
    let future = start_future(dialog, kind);
    spawn_future_then(Some(ctx.clone()), future, thread_name, on_picked)
}

/// Open a native dialog of `kind` on the UI thread and run `on_picked` on a
/// named background thread without creating an intermediate channel (for
/// callers that push into an existing event sender).
pub(crate) fn spawn_dialog_callback<F>(
    repaint: Option<egui::Context>,
    dialog: rfd::AsyncFileDialog,
    kind: DialogKind,
    thread_name: &str,
    on_picked: F,
) -> std::io::Result<()>
where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    let future = start_future(dialog, kind);
    spawn_future_callback(repaint, future, thread_name, on_picked)
}

/// Await an already-started `DialogFuture` on a named background thread
/// carrying `standards::carried`, transform the picked path with `on_picked`,
/// send the result, and wake `repaint` if present.
pub(crate) fn spawn_future_then<T, F>(
    repaint: Option<egui::Context>,
    future: DialogFuture,
    thread_name: &str,
    on_picked: F,
) -> std::io::Result<Receiver<T>>
where
    T: Send + 'static,
    F: FnOnce(Option<PathBuf>) -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    spawn_future_callback(repaint, future, thread_name, move |picked| {
        let _ = tx.send(on_picked(picked));
    })?;
    Ok(rx)
}

fn spawn_future_callback<F>(
    repaint: Option<egui::Context>,
    future: DialogFuture,
    thread_name: &str,
    on_picked: F,
) -> std::io::Result<()>
where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    std::thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(sparksmith_core::library::standards::carried(move || {
            let picked = pollster::block_on(future).map(|handle| handle.path().to_path_buf());
            on_picked(picked);
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialog_defaults_when_no_parent_registered() {
        let ctx = egui::Context::default();
        let _d = dialog(&ctx);
        let _d_opt = dialog_opt(Some(&ctx));
        let _d_none = dialog_opt(None);
    }

    #[test]
    fn spawn_future_then_delivers_picked_path_and_carries_standards() -> Result<(), String> {
        let _ = crate::test_materials()?;
        let ctx = egui::Context::default();
        let expected = PathBuf::from("/tmp/sparksmith-picker-test.sparksmith");
        let future: DialogFuture = Box::pin(std::future::ready(Some(rfd::FileHandle::from(
            expected.clone(),
        ))));
        let rx = spawn_future_then(
            Some(ctx),
            future,
            "sparksmith-picker-unit-test",
            move |picked| {
                // Verify standards context was carried into the worker thread.
                let has_standards =
                    sparksmith_core::library::standards::Context::current().is_ok();
                (picked, has_standards)
            },
        )
        .map_err(|e| format!("spawn failed: {e}"))?;
        let (got, has_standards) = rx.recv().map_err(|e| format!("recv failed: {e}"))?;
        assert_eq!(got, Some(expected));
        assert!(
            has_standards,
            "picker worker must carry the active standards context"
        );
        Ok(())
    }

    #[test]
    fn spawn_future_then_delivers_none_on_cancel() -> Result<(), String> {
        let future: DialogFuture = Box::pin(std::future::ready(None));
        let rx = spawn_future_then(None, future, "sparksmith-picker-cancel-test", |picked| {
            picked
        })
        .map_err(|e| format!("spawn failed: {e}"))?;
        let got = rx.recv().map_err(|e| format!("recv failed: {e}"))?;
        assert_eq!(got, None);
        Ok(())
    }
}
