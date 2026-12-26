use super::pipeline::{Action, Pipeline};
use super::{READ_SIZE, ReadBlock, Usb};
use std::{
    fs::{self, File, OpenOptions},
    io,
    mem::{offset_of, size_of},
    os::fd::AsRawFd,
    path::Path,
    ptr,
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

pub(super) fn paths() -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    let root = Path::new("/sys/bus/usb/devices");
    if !root.exists() {
        return Ok(found);
    }
    for entry in fs::read_dir(root)?.flatten() {
        let base = entry.path();
        let attr = |name: &str| {
            fs::read_to_string(base.join(name))
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        };
        if attr("idVendor") != "03f0" || attr("idProduct") != "52b1" {
            continue;
        }
        let interface = format!("{}:1.0", entry.file_name().to_string_lossy());
        if attr(&format!("{interface}/bInterfaceClass")) != "07"
            || attr(&format!("{interface}/bInterfaceSubClass")) != "00"
            || attr(&format!("{interface}/bInterfaceProtocol")) != "00"
        {
            continue;
        }
        if let (Ok(bus), Ok(dev)) = (attr("busnum").parse::<u16>(), attr("devnum").parse::<u16>()) {
            found.push(format!("/dev/bus/usb/{bus:03}/{dev:03}"));
        }
    }
    Ok(found)
}

// linux/usbdevice_fs.h, _IOWR('U', nr, T). ioctl returns the actual byte count.
#[repr(C)]
struct Control {
    kind: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut u8,
}
#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: *const u8,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    number_of_packets: i32,
    error_count: i32,
    signr: u32,
    usercontext: *mut libc::c_void,
}
const _: () = {
    assert!(size_of::<Urb>() == 56);
    assert!(offset_of!(Urb, buffer) == 16);
    assert!(offset_of!(Urb, actual_length) == 28);
    assert!(offset_of!(Urb, usercontext) == 48);
};
const USBDEVFS_URB_TYPE_BULK: u8 = 3;
const USBDEVFS_SUBMITURB: libc::c_ulong =
    2 << 30 | (size_of::<Urb>() as libc::c_ulong) << 16 | 0x550a;
const USBDEVFS_DISCARDURB: libc::c_ulong = 0x550b;
const USBDEVFS_REAPURBNDELAY: libc::c_ulong =
    1 << 30 | (size_of::<*mut Urb>() as libc::c_ulong) << 16 | 0x550d;

const OUT: usize = 2;

// usbfs has a single completion queue for all endpoints on this file.
// Keep URB addresses fixed, route completions by address, consume IN in
// submission order. Kernel copies IN data to userspace only during REAP.
#[derive(Default)]
struct Queue {
    urbs: [Option<Box<Urb>>; 3],
    pending: [bool; 3],
    buffers: [Option<ReadBlock>; 2],
    fault: Option<super::pipeline::Fault>,
    polling: bool,
    aborted: bool,
}
// Raw pointers belong to the fixed URBs. Access and REAP are serialized
// by the queue mutex. OUT is copied by usbfs during SUBMIT (no mmap).
unsafe impl Send for Queue {}

impl Queue {
    fn failure(&self) -> io::Error {
        self.fault
            .as_ref()
            .map_or_else(Device::aborted_err, super::pipeline::Fault::error)
    }
    fn fail(&mut self, e: &io::Error) {
        self.fault
            .get_or_insert_with(|| super::pipeline::Fault::capture(e));
    }

    fn prepare(&mut self, index: usize, data: *const u8, len: usize) -> io::Result<*mut Urb> {
        if self.aborted {
            return Err(self.failure());
        }
        if self.pending[index] {
            return Err(io::Error::other("USB 传输尚未完成"));
        }
        let urb = self.urbs[index].get_or_insert_with(|| {
            Box::new(Urb {
                kind: USBDEVFS_URB_TYPE_BULK,
                endpoint: if index == OUT { 1 } else { 0x81 },
                status: 0,
                flags: 0,
                buffer: ptr::null(),
                buffer_length: 0,
                actual_length: 0,
                start_frame: 0,
                number_of_packets: 0,
                error_count: 0,
                signr: 0,
                usercontext: ptr::null_mut(),
            })
        });
        urb.buffer = data;
        urb.buffer_length = len as i32;
        urb.status = 0;
        urb.actual_length = 0;
        Ok(&raw mut **urb)
    }

    fn submit(&mut self, fd: i32, index: usize, data: *const u8, len: usize) -> io::Result<()> {
        let urb = self.prepare(index, data, len)?;
        loop {
            if unsafe { libc::ioctl(fd, USBDEVFS_SUBMITURB as _, urb) } >= 0 {
                break;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        self.pending[index] = true;
        Ok(())
    }

    fn post_read(&mut self, fd: i32, index: usize) -> io::Result<()> {
        let buf = self.buffers[index].get_or_insert_with(|| Box::new([0; READ_SIZE]));
        let ptr = buf.as_mut_ptr();
        self.submit(fd, index, ptr, READ_SIZE)
    }

    fn complete(&mut self, ptr: *mut Urb) -> io::Result<()> {
        for (i, slot) in self.urbs.iter().enumerate() {
            if self.pending[i] && slot.as_deref().is_some_and(|u| std::ptr::eq(u, ptr)) {
                self.pending[i] = false;
                return Ok(());
            }
        }
        Err(io::Error::other("USB 返回未知传输请求"))
    }

    fn result(&self, index: usize) -> io::Result<usize> {
        let urb = self.urbs[index].as_ref().unwrap();
        if urb.status != 0 {
            return Err(io::Error::from_raw_os_error(-urb.status));
        }
        if !(0..=urb.buffer_length).contains(&urb.actual_length) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "USB 返回长度异常",
            ));
        }
        Ok(urb.actual_length as usize)
    }
}

pub(super) struct Device {
    pipeline: Mutex<Pipeline>,
    // Close first: usbfs cancels and frees any unreaped URBs on close.
    file: File,
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Device {
    pub(super) fn open(path: &str) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|err| {
                if err.kind() == io::ErrorKind::PermissionDenied {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("USB 权限不足，请为 {path} 配置 S2 的 udev 规则"),
                    )
                } else {
                    err
                }
            })?;
        let dev = Self {
            pipeline: Mutex::default(),
            file,
            queue: Mutex::new(Queue::default()),
            changed: Condvar::new(),
        };
        dev.ioctl(2, 15, &mut 0u32).map_err(|e| {
            if e.raw_os_error() == Some(libc::EBUSY) {
                io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "无线板卡正被其他程序占用，请关闭占用程序后重试",
                )
            } else {
                io::Error::other(format!("无法独占无线板卡接口，请检查设备占用：{e}"))
            }
        })?;
        Ok(dev) // close(2) also releases the claimed interface.
    }
    fn ioctl<T>(&self, direction: u32, number: u32, arg: &mut T) -> io::Result<usize> {
        let code = direction << 30 | (size_of::<T>() as u32) << 16 | 0x5500 | number;
        // Never replay a state-changing control transfer after an interruption.
        let n = unsafe { libc::ioctl(self.file.as_raw_fd(), code as _, arg as *mut T) };
        if n >= 0 {
            return Ok(n as usize);
        }
        Err(io::Error::last_os_error())
    }
    fn aborted_err() -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionReset, "无线会话已断开")
    }
    fn reap_ndelay(&self) -> io::Result<Option<*mut Urb>> {
        let mut reaped: *mut Urb = ptr::null_mut();
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                USBDEVFS_REAPURBNDELAY as _,
                &mut reaped,
            )
        };
        if rc == 0 {
            Ok(Some(reaped))
        } else {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EAGAIN) || e.kind() == io::ErrorKind::Interrupted {
                Ok(None)
            } else {
                Err(e)
            }
        }
    }

    fn cancel(&self, q: &mut Queue) {
        if q.aborted {
            return;
        }
        q.aborted = true;
        for (i, slot) in q.urbs.iter().enumerate() {
            if q.pending[i] {
                let ptr: *const Urb = slot.as_deref().unwrap();
                unsafe {
                    libc::ioctl(self.file.as_raw_fd(), USBDEVFS_DISCARDURB as _, ptr);
                }
            }
        }
        self.changed.notify_all();
    }

    fn wait<'a>(
        &'a self,
        mut q: MutexGuard<'a, Queue>,
        index: usize,
        deadline: Option<Instant>,
    ) -> io::Result<MutexGuard<'a, Queue>> {
        loop {
            if q.aborted {
                return Err(q.failure());
            }
            if !q.pending[index] {
                return Ok(q);
            }
            let mut timeout = Duration::from_millis(100);
            if let Some(end) = deadline {
                timeout = timeout.min(end.saturating_duration_since(Instant::now()));
                if timeout.is_zero() {
                    let err = io::Error::new(io::ErrorKind::TimedOut, "USB 写入超时");
                    q.fail(&err);
                    self.cancel(&mut q);
                    return Err(err);
                }
            }
            // One poller for both directions. A second waiter must not miss
            // its completion while the first waiter drains the shared fd.
            if q.polling {
                q = self.changed.wait_timeout(q, timeout).unwrap().0;
                continue;
            }
            q.polling = true;
            drop(q);
            let mut pfd = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout.as_millis().max(1) as i32) };
            let poll_err = (rc < 0).then(io::Error::last_os_error);
            q = self.queue.lock().unwrap();
            q.polling = false;
            self.changed.notify_all();
            if q.aborted {
                return Err(q.failure());
            }
            if let Some(err) = poll_err {
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                q.fail(&err);
                self.cancel(&mut q);
                return Err(err);
            }
            if rc > 0 {
                let result = self.reap_ndelay().and_then(|done| match done {
                    Some(ptr) => q.complete(ptr),
                    None if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 => {
                        Err(io::Error::from_raw_os_error(libc::ENODEV))
                    }
                    None => Ok(()),
                });
                if let Err(e) = result {
                    q.fail(&e);
                    self.cancel(&mut q);
                    return Err(e);
                }
            }
        }
    }
}
impl Usb for Device {
    fn control(&self, request: u8, value: u16, data: &mut [u8]) -> io::Result<usize> {
        let mut control = Control {
            kind: super::direction(request),
            request,
            value,
            index: 0,
            length: data.len() as u16,
            timeout: crate::lifecycle::CONTROL_MS,
            data: data.as_mut_ptr(),
        };
        let end = Instant::now() + Duration::from_millis(control.timeout.into());
        let mut retries = 2;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            control.timeout = left.as_millis().max(1) as u32;
            match self.ioctl(3, 0, &mut control) {
                Err(e)
                    if retries > 0
                        && control.kind == 0xc1
                        && e.kind() == io::ErrorKind::Interrupted =>
                {
                    retries -= 1
                }
                result => return result,
            }
        }
    }
    fn read_block(&self, data: &mut ReadBlock) -> io::Result<usize> {
        let fd = self.file.as_raw_fd();

        self.pipeline.lock().unwrap().read(data, |action, block| {
            let mut q = self.queue.lock().unwrap();
            match action {
                Action::Submit(i) => {
                    q.post_read(fd, i)?;
                    Ok(0)
                }
                Action::Complete(i) => {
                    let mut q = self.wait(q, i, None)?;
                    let n = q.result(i)?;
                    std::mem::swap(q.buffers[i].as_mut().unwrap(), block);
                    Ok(n)
                }
            }
        })
    }
    fn summary(&self) -> String {
        self.pipeline.lock().unwrap().summary()
    }

    fn write(&self, data: &[u8], timeout_ms: u32) -> io::Result<usize> {
        let mut q = self.queue.lock().unwrap();
        if let Err(e) = q.submit(self.file.as_raw_fd(), OUT, data.as_ptr(), data.len()) {
            q.fail(&e);
            self.cancel(&mut q);
            return Err(e);
        }
        let end = Instant::now() + Duration::from_millis(timeout_ms.into());
        let mut q = self.wait(q, OUT, Some(end))?;
        let r = q.result(OUT);
        if let Err(e) = &r {
            q.fail(e);
            self.cancel(&mut q);
        }
        r
    }

    fn abort(&self) {
        self.cancel(&mut self.queue.lock().unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_failure_survives_cross_direction_cancel() {
        let mut q = Queue::default();
        q.fail(&io::Error::from_raw_os_error(libc::ENODEV));
        q.aborted = true;
        q.fail(&Device::aborted_err());
        assert_eq!(
            q.prepare(0, ptr::null(), 1).unwrap_err().raw_os_error(),
            Some(libc::ENODEV)
        );
    }
    #[test]
    fn interleaved_urb_completion_order_and_status() {
        let mut q = Queue::default();
        let a = q.prepare(0, ptr::null(), READ_SIZE).unwrap();
        let b = q.prepare(1, ptr::null(), READ_SIZE).unwrap();
        let out = q.prepare(OUT, ptr::null(), 8192).unwrap();
        q.pending = [true; 3];
        assert!(q.prepare(0, ptr::null(), READ_SIZE).is_err());
        q.urbs[1].as_mut().unwrap().actual_length = 64;
        q.urbs[OUT].as_mut().unwrap().actual_length = 801;
        q.complete(b).unwrap();
        q.complete(out).unwrap();
        assert!(q.pending[0]);
        assert_eq!(q.result(OUT).unwrap(), 801);
        assert!(q.complete(out).is_err());
        q.complete(a).unwrap();
        assert_eq!(q.result(0).unwrap(), 0);
        assert_eq!(q.result(1).unwrap(), 64);
        assert_eq!(q.prepare(0, ptr::null(), READ_SIZE).unwrap(), a);
        q.urbs[0].as_mut().unwrap().actual_length = 4097;
        assert_eq!(q.result(0).unwrap_err().kind(), io::ErrorKind::InvalidData);
        q.urbs[0].as_mut().unwrap().status = -libc::ENODEV;
        assert_eq!(q.result(0).unwrap_err().raw_os_error(), Some(libc::ENODEV));
        q.aborted = true;
        assert!(q.prepare(1, ptr::null(), READ_SIZE).is_err());
    }
}
