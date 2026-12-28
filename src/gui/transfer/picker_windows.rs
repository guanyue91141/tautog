use super::{RawWindowHandle, Selection, Sender, io};
use std::{cell::RefCell, ptr};
use windows_sys::Win32::{
    Foundation::HWND,
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
        EnumThreadWindows, GCW_ATOM, GetClassLongW, KillTimer, PostMessageW, SetTimer, WM_CLOSE,
    },
};

pub(super) fn parent(handle: RawWindowHandle) -> io::Result<isize> {
    match handle {
        RawWindowHandle::Win32(w) => Ok(w.hwnd.get()),
        _ => Err(io::Error::other("未找到 Windows 主窗口")),
    }
}

// The shell pumps messages on this dedicated STA while IFileOpenDialog is
// open. Only close dialogs on this thread if the owning session goes away.
thread_local! {
    static REPLY: RefCell<Option<Sender<Selection>>> = const { RefCell::new(None) };
}
unsafe extern "system" fn check_session(_: HWND, _: u32, _: usize, _: u32) {
    unsafe extern "system" fn close_dialog(hwnd: HWND, _: isize) -> i32 {
        unsafe {
            if GetClassLongW(hwnd, GCW_ATOM) == 32770 {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }
    if REPLY.with_borrow(|tx| tx.as_ref().is_some_and(Sender::is_closed)) {
        unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(close_dialog), 0) };
    }
}

pub(super) fn choose(owner: isize, tx: &Sender<Selection>) -> Selection {
    let _apartment = windows_core::init_sta().map_err(io::Error::other)?;
    let timer = unsafe { SetTimer(ptr::null_mut(), 0, 150, Some(check_session)) };
    if timer == 0 {
        return Err(io::Error::last_os_error());
    }
    REPLY.set(Some(tx.clone()));
    let files = windows_pickers::OpenFilePicker::new()
        .title("发送文件")
        .commit_label("发送")
        .show_multiple_for_hwnd(owner as HWND);
    unsafe { KillTimer(ptr::null_mut(), timer) };
    REPLY.set(None);
    files.map_err(io::Error::other)
}
