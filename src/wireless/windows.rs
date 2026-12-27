use super::pipeline::{Action, Pipeline};
use super::{READ_SIZE, ReadBlock, Usb};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::{
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, Usb::*},
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED,
            ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING},
        System::{
            IO::{CancelIoEx, OVERLAPPED},
            Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects},
        },
    },
    core::GUID,
};

pub(super) fn paths() -> io::Result<Vec<String>> {
    let class = GUID::from_u128(0x612216be_ad68_4a84_9a12_7ba0846bc367);
    let mut size = 0;
    let mut buf;
    // cfgmgr32 sizes the UTF-16 MULTI_SZ in characters, including terminators.
    unsafe {
        if CM_Get_Device_Interface_List_SizeW(&mut size, &class, null(), 0) != 0 {
            return Err(io::Error::other("无法枚举 S2 WinUSB 接口"));
        }
        buf = vec![0; size as usize];
        if CM_Get_Device_Interface_ListW(&class, null(), buf.as_mut_ptr(), size, 0) != 0 {
            return Err(io::Error::other("USB 设备列表已变化，请刷新"));
        }
    }
    Ok(buf
        .split(|w| *w == 0)
        .filter_map(|s| String::from_utf16(s).ok())
        .filter(|path| is_bridge(path))
        .collect())
}

fn is_bridge(path: &str) -> bool {
    path.split('#')
        .nth(1)
        .is_some_and(|id| id.eq_ignore_ascii_case("vid_03f0&pid_52b1"))
}

#[test]
fn bridge_hardware_id_is_exact() {
    let path = r"\\?\USB#VID_03F0&PID_52B1#AABBCCDDEEFF#{guid}";
    assert!(is_bridge(path));
    assert!(!is_bridge(&path.replace("03F0", "FFFF")));
    assert!(!is_bridge(&path.replace("52B1", "52B10")));
    assert!(!is_bridge("missing"));
}

// The buffer and OVERLAPPED have stable heap addresses until completion.
// Only the reader touches them. Abort signals the event without taking the
// reader lock, and Drop cancels and drains any queued request before Free.
struct ReadSlot {
    data: ReadBlock,
    ov: Box<OVERLAPPED>,
    event: OwnedHandle,
    pending: bool,
    wait_event: bool,
}
impl ReadSlot {
    fn new() -> io::Result<Self> {
        let event = create_event()?;
        Ok(Self {
            data: Box::new([0; READ_SIZE]),
            ov: Box::new(OVERLAPPED::default()),
            event,
            pending: false,
            wait_event: false,
        })
    }
    fn submit(&mut self, dev: &Device) -> io::Result<()> {
        debug_assert!(!self.pending);
        if dev.aborted.load(Ordering::Acquire) {
            return Err(super::pipeline::cancelled());
        }
        let event = self.event.as_raw_handle();
        check(unsafe { ResetEvent(event) })?;
        *self.ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let ok = unsafe {
            WinUsb_ReadPipe(
                dev.handle,
                0x81,
                self.data.as_mut_ptr(),
                READ_SIZE as u32,
                null_mut(),
                &raw mut *self.ov,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
        }
        self.wait_event = ok == 0;
        self.pending = true;
        Ok(())
    }
    fn cancel(&mut self, handle: WINUSB_INTERFACE_HANDLE, file: &OwnedHandle) {
        if self.pending {
            unsafe {
                let mut ignored = 0;
                CancelIoEx(file.as_raw_handle(), &raw const *self.ov);
                WinUsb_GetOverlappedResult(handle, &raw mut *self.ov, &mut ignored, 1);
            }
            self.pending = false;
        }
    }
    fn finish(&mut self, dev: &Device) -> io::Result<usize> {
        debug_assert!(self.pending);
        if self.wait_event {
            let events = [self.event.as_raw_handle(), dev.abort_event.as_raw_handle()];
            let rc = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, u32::MAX) };
            if rc != WAIT_OBJECT_0 {
                let e = if rc == WAIT_OBJECT_0 + 1 {
                    super::pipeline::cancelled()
                } else {
                    io::Error::last_os_error()
                };
                self.cancel(dev.handle, &dev.file);
                return Err(e);
            }
        }
        // WinUSB supplies the authoritative byte count here, including
        // immediate completions and zero-length packets.
        let mut n = 0;
        let ok = unsafe { WinUsb_GetOverlappedResult(dev.handle, &raw mut *self.ov, &mut n, 1) };
        self.pending = false;
        check(ok)?;
        Ok(n as usize)
    }
}

pub(super) struct Device {
    pipeline: Mutex<Pipeline>,
    handle: WINUSB_INTERFACE_HANDLE,
    file: OwnedHandle,
    abort_event: OwnedHandle,
    aborted: AtomicBool,
    reads: Mutex<Option<[ReadSlot; 2]>>,
}
// WinUSB supports simultaneous operations on independent pipes. The last Arc
// drains the read queue before freeing the interface and its backing file.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}
impl Drop for Device {
    fn drop(&mut self) {
        if let Some(slots) = self.reads.get_mut().unwrap_or_else(|e| e.into_inner()) {
            for slot in slots {
                slot.cancel(self.handle, &self.file);
            }
        }
        unsafe {
            WinUsb_Free(self.handle);
        }
    }
}
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn create_event() -> io::Result<OwnedHandle> {
    let raw = unsafe { CreateEventW(null(), 1, 0, null()) };
    if raw.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
}
impl Device {
    pub(super) fn open(path: &str) -> io::Result<Self> {
        let name: Vec<_> = path.encode_utf16().chain([0]).collect();
        unsafe {
            let file = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            );
            if file == INVALID_HANDLE_VALUE {
                let e = io::Error::last_os_error();
                return Err(match e.raw_os_error().map(|v| v as u32) {
                    Some(ERROR_SHARING_VIOLATION) => {
                        io::Error::new(io::ErrorKind::ResourceBusy, "无线板卡正被其他程序占用")
                    }
                    Some(ERROR_ACCESS_DENIED) => io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "无权打开无线板卡，请检查 USB 权限及设备占用",
                    ),
                    _ => e,
                });
            }
            let owned = OwnedHandle::from_raw_handle(file);
            let abort_event = create_event()?;
            let mut handle = null_mut();
            check(WinUsb_Initialize(file, &mut handle))?;
            let dev = Self {
                pipeline: Mutex::default(),
                handle,
                file: owned,
                abort_event,
                aborted: AtomicBool::new(false),
                reads: Mutex::new(None),
            };
            // The heartbeat cancels idle reads. A timeout during a partial
            // multi-packet request could otherwise discard bytes.
            dev.timeout(0x81, 0)?;
            let ignore_short = 0u8;
            check(WinUsb_SetPipePolicy(
                dev.handle,
                0x81,
                IGNORE_SHORT_PACKETS,
                1,
                (&raw const ignore_short).cast(),
            ))?;
            Ok(dev)
        }
    }
    fn timeout(&self, ep: u8, ms: u32) -> io::Result<()> {
        check(unsafe {
            WinUsb_SetPipePolicy(
                self.handle,
                ep,
                PIPE_TRANSFER_TIMEOUT,
                4,
                (&raw const ms).cast(),
            )
        })
    }
}
impl Usb for Device {
    fn control(&self, request: u8, value: u16, data: &mut [u8]) -> io::Result<usize> {
        let packet = WINUSB_SETUP_PACKET {
            RequestType: super::direction(request),
            Request: request,
            Value: value,
            Index: 0,
            Length: data.len() as u16,
        };
        // EP0 policy support varies. Own the timeout via the OVERLAPPED
        // event and drain cancellation before releasing the caller's buffer.
        let event = create_event()?;
        let mut ov = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let mut n = 0;
        let closing = matches!(request, 0x33 | 0x38);
        if !closing && self.aborted.load(Ordering::Acquire) {
            return Err(super::pipeline::cancelled());
        }
        let ok = unsafe {
            WinUsb_ControlTransfer(
                self.handle,
                packet,
                data.as_mut_ptr(),
                data.len() as u32,
                &mut n,
                &raw mut ov,
            )
        };
        if ok != 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(err);
        }
        let handles = [event.as_raw_handle(), self.abort_event.as_raw_handle()];
        let wait = unsafe {
            WaitForMultipleObjects(
                if closing { 1 } else { 2 },
                handles.as_ptr(),
                0,
                crate::lifecycle::CONTROL_MS,
            )
        };
        if wait == WAIT_OBJECT_0 {
            check(unsafe { WinUsb_GetOverlappedResult(self.handle, &raw mut ov, &mut n, 1) })?;
            return Ok(n as usize);
        }
        let failure = match wait {
            WAIT_TIMEOUT => io::Error::new(io::ErrorKind::TimedOut, "USB 控制传输超时"),
            x if x == WAIT_OBJECT_0 + 1 => super::pipeline::cancelled(),
            _ => io::Error::last_os_error(),
        };
        unsafe {
            CancelIoEx(self.file.as_raw_handle(), &raw mut ov);
            WinUsb_GetOverlappedResult(self.handle, &raw mut ov, &mut n, 1);
        }
        Err(failure)
    }
    fn read_block(&self, data: &mut ReadBlock) -> io::Result<usize> {
        let mut pipeline = self.pipeline.lock().unwrap();
        let mut reads = self.reads.lock().unwrap();
        if reads.is_none() {
            reads.replace([ReadSlot::new()?, ReadSlot::new()?]);
        }
        let slots = reads.as_mut().unwrap();
        pipeline.read(data, |action, block| {
            let result = (|| match action {
                Action::Submit(i) => {
                    slots[i].submit(self)?;
                    Ok(0)
                }
                Action::Complete(i) => {
                    let n = slots[i].finish(self)?;
                    std::mem::swap(&mut slots[i].data, block);
                    Ok(n)
                }
            })();
            result.map_err(|e: io::Error| {
                // Completion can win the wait race against abort_event.
                if e.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
                    && self.aborted.load(Ordering::Acquire)
                {
                    super::pipeline::cancelled()
                } else {
                    e
                }
            })
        })
    }
    fn summary(&self) -> String {
        self.pipeline.lock().unwrap().summary()
    }

    fn write(&self, data: &[u8], timeout_ms: u32) -> io::Result<usize> {
        if self.aborted.load(Ordering::Acquire) {
            return Err(super::pipeline::cancelled());
        }
        let event = create_event()?;
        let mut ov = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let mut n = 0;
        let ok = unsafe {
            WinUsb_WritePipe(
                self.handle,
                1,
                data.as_ptr(),
                data.len() as u32,
                &mut n,
                &raw mut ov,
            )
        };
        if ok != 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(err);
        }
        // Waiting on abort_event closes the check->submit race without short-timeout retries.
        let handles = [event.as_raw_handle(), self.abort_event.as_raw_handle()];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
        match wait {
            WAIT_OBJECT_0 => {
                check(unsafe { WinUsb_GetOverlappedResult(self.handle, &raw mut ov, &mut n, 0) })?;
                Ok(n as usize)
            }
            x if x == WAIT_OBJECT_0 + 1 => unsafe {
                CancelIoEx(self.file.as_raw_handle(), &raw mut ov);
                WinUsb_AbortPipe(self.handle, 1);
                let _ = WinUsb_GetOverlappedResult(self.handle, &raw mut ov, &mut n, 1);
                Err(super::pipeline::cancelled())
            },
            WAIT_TIMEOUT => unsafe {
                CancelIoEx(self.file.as_raw_handle(), &raw mut ov);
                WinUsb_AbortPipe(self.handle, 1);
                let _ = WinUsb_GetOverlappedResult(self.handle, &raw mut ov, &mut n, 1);
                // A cancelled transfer may have delivered a prefix. End this generation.
                Err(io::Error::new(io::ErrorKind::TimedOut, "USB 写入超时"))
            },
            _ => {
                let wait_err = io::Error::last_os_error();
                unsafe {
                    CancelIoEx(self.file.as_raw_handle(), &raw mut ov);
                    let _ = WinUsb_GetOverlappedResult(self.handle, &raw mut ov, &mut n, 1);
                }
                Err(wait_err)
            }
        }
    }
    fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        unsafe {
            SetEvent(self.abort_event.as_raw_handle());
            WinUsb_AbortPipe(self.handle, 0x81);
            WinUsb_AbortPipe(self.handle, 1);
        }
    }
}
