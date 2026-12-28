//! The desktop owns the file chooser. Each request has a separate reply
//! channel so a disconnect can dismiss it without blocking the GUI.
use async_channel::{Receiver, Sender};
use eframe::egui::Context;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{io, path::PathBuf, thread};

#[cfg(target_os = "linux")]
#[path = "picker_linux.rs"]
mod os;
#[cfg(windows)]
#[path = "picker_windows.rs"]
mod os;

pub(super) type Selection = io::Result<Vec<PathBuf>>;

pub(super) fn open(ctx: &Context, frame: &eframe::Frame) -> io::Result<Receiver<Selection>> {
    let parent = os::parent(frame.window_handle().map_err(io::Error::other)?.as_raw())?;
    let (tx, rx) = async_channel::bounded(1);
    let ctx = ctx.clone();
    thread::Builder::new()
        .name("file-picker".into())
        .spawn(move || {
            if !tx.is_closed() {
                let result = os::choose(parent, &tx);
                if tx.try_send(result).is_ok() {
                    ctx.request_repaint();
                }
            }
        })?;
    Ok(rx)
}

#[cfg(test)]
#[test]
#[ignore = "Requires a separate desktop and a driver to select two files, then cancel"]
fn native_multiselect_cancel_and_disconnect() {
    let root = PathBuf::from(std::env::var_os("TAUTOG_PICKER_TEST_DIR").unwrap());
    let mut expected = vec![root.join("A 1.txt"), root.join("中文 #2.txt")];
    assert!(expected.iter().all(|f| f.is_file()));
    // Match production: each OS picker runs on a fresh thread and has a
    // distinct reply channel, including after the user closes a dialog.
    let start = || {
        let (tx, rx) = async_channel::bounded(1);
        let job = thread::spawn(move || os::choose(Default::default(), &tx).unwrap());
        (job, rx)
    };
    let (open, _reply) = start();
    let mut paths = open.join().unwrap();
    paths.sort();
    expected.sort();
    assert_eq!(paths, expected);
    let (cancel, _reply) = start();
    assert!(cancel.join().unwrap().is_empty());
    let (disconnect, reply) = start();
    thread::sleep(std::time::Duration::from_secs(3));
    assert!(!disconnect.is_finished(), "dialog closed before disconnect");
    drop(reply);
    assert!(disconnect.join().unwrap().is_empty());
}
