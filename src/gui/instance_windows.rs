use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    io, ptr,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{
            CloseHandle, HANDLE, HWND, LPARAM, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
        UI::WindowsAndMessaging::{
            EnumWindows, GetPropW, IsIconic, SW_RESTORE, SetForegroundWindow, SetPropW,
            ShowWindowAsync,
        },
    },
    core::{BOOL, PCWSTR, w},
};

// Local\ is scoped to the interactive Windows session. Titles change with
// the transport, so mark only the actual eframe window, never the worker.
const MUTEX: PCWSTR = w!("Local\\Tautog.Desktop");
const WINDOW: PCWSTR = w!("Tautog.Desktop.MainWindow");

pub(super) struct Instance(HANDLE);

impl Instance {
    pub fn acquire() -> io::Result<Option<Self>> {
        Self::claim(MUTEX, activate)
    }

    fn claim(name: PCWSTR, activate: impl Fn() -> bool) -> io::Result<Option<Self>> {
        let handle = unsafe { CreateMutexW(ptr::null(), 0, name) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // A concurrent launch can precede creation of the first HWND. Wait
        // briefly for it, taking over if that process exits during startup.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut wait = 0;
        loop {
            match unsafe { WaitForSingleObject(handle, wait) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Ok(Some(Self(handle))),
                WAIT_TIMEOUT => {
                    if activate() || Instant::now() >= deadline {
                        unsafe { CloseHandle(handle) };
                        return Ok(None);
                    }
                    wait = 40;
                }
                _ => {
                    let e = io::Error::last_os_error();
                    unsafe { CloseHandle(handle) };
                    return Err(e);
                }
            }
        }
    }

    pub fn attach(&mut self, cc: &eframe::CreationContext<'_>) -> io::Result<()> {
        let RawWindowHandle::Win32(window) = cc.window_handle().map_err(io::Error::other)?.as_raw()
        else {
            return Err(io::Error::other("无法取得主窗口句柄"));
        };
        let hwnd = window.hwnd.get() as HWND;
        if unsafe { SetPropW(hwnd, WINDOW, hwnd) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

fn activate() -> bool {
    unsafe extern "system" fn find(hwnd: HWND, output: LPARAM) -> BOOL {
        if unsafe { GetPropW(hwnd, WINDOW) } == hwnd {
            // EnumWindows calls us synchronously with the local below.
            unsafe { *(output as *mut HWND) = hwnd };
            return 0;
        }
        1
    }
    let mut hwnd: HWND = ptr::null_mut();
    unsafe {
        EnumWindows(Some(find), (&raw mut hwnd) as LPARAM);
        if hwnd.is_null() {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindowAsync(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competing_launch_activates_then_lock_is_reusable() {
        let name = format!("Local\\Tautog.Test.{}\0", std::process::id())
            .encode_utf16()
            .collect::<Vec<_>>();
        let first = Instance::claim(name.as_ptr(), || panic!())
            .unwrap()
            .unwrap();
        // Win32 mutex ownership is recursive on the same thread.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let called = std::cell::Cell::new(false);
                    let other = Instance::claim(name.as_ptr(), || {
                        called.set(true);
                        true
                    })
                    .unwrap();
                    assert!(other.is_none() && called.get());
                })
                .join()
                .unwrap();
        });
        drop(first);
        assert!(
            Instance::claim(name.as_ptr(), || panic!())
                .unwrap()
                .is_some()
        );
    }
}
