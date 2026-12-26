//! Private GUI-to-worker cancellation pipe. Never queue stop behind pasted text.
//! Only the parent holds a writer. Parent death also wakes the worker.
use std::io::{self, Read, Write};
use std::process::{Child, Command};
const FLAG: &str = "TAUTOG_GUI_PIPE";

pub fn spawn(command: &mut Command, pin: &[u8]) -> io::Result<(Child, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    command.env(FLAG, "1");
    #[cfg(unix)]
    let id = {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        let fd = reader.as_raw_fd();
        // Only clear CLOEXEC in this child. The command is used for one spawn.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        fd as u64
    };
    let mut child = command.spawn()?;
    let setup = (|| -> io::Result<()> {
        #[cfg(windows)]
        let id = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::{
                Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle},
                System::Threading::GetCurrentProcess,
            };
            let mut other = std::ptr::null_mut();
            // The duplicate belongs to the child process and is non-inheritable.
            if unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    reader.as_raw_handle(),
                    child.as_raw_handle(),
                    &mut other,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            other as u64
        };
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(&id.to_le_bytes())?;
        stdin.write_all(pin)
    })();
    if let Err(e) = setup {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok((child, writer))
}

pub struct StopReader(usize);
impl StopReader {
    pub fn receive() -> io::Result<Option<Self>> {
        if std::env::var_os(FLAG).is_none() {
            return Ok(None);
        }
        let mut bytes = [0; 8];
        io::stdin().lock().read_exact(&mut bytes)?;
        let id = u64::from_le_bytes(bytes) as usize;
        #[cfg(unix)]
        if id < 3
            || id > i32::MAX as usize
            || unsafe { libc::fcntl(id as i32, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
        {
            return Err(io::Error::other("无效的停止管道"));
        }
        Ok(Some(Self(id)))
    }
    pub fn wait(self) {
        let mut byte = 0u8;
        #[cfg(unix)]
        loop {
            // The worker owns this descriptor for its entire lifetime.
            let n = unsafe { libc::read(self.0 as i32, (&raw mut byte).cast(), 1) };
            if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        #[cfg(windows)]
        unsafe {
            let mut n = 0;
            windows_sys::Win32::Storage::FileSystem::ReadFile(
                self.0 as _,
                &raw mut byte,
                1,
                &mut n,
                std::ptr::null_mut(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn child_wait() {
        if let Some(reader) = StopReader::receive().unwrap() {
            let mut pin = [0; 6];
            io::stdin().read_exact(&mut pin).unwrap();
            assert_eq!(&pin, b"012345");
            println!("PIPE_READY");
            reader.wait();
        }
    }
    #[test]
    fn stop_pipe_works_while_input_remains_open() {
        use std::io::BufRead;
        use std::process::Stdio;
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "stop_pipe::tests::child_wait", "--nocapture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let (mut child, stop) = spawn(&mut command, b"012345").unwrap();
        let mut out = io::BufReader::new(child.stdout.take().unwrap());
        let ready = out
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .any(|x| x.contains("PIPE_READY"));
        assert!(ready);
        let stdin = child.stdin.take().unwrap();
        assert!(child.try_wait().unwrap().is_none());
        drop(stop);
        for _ in 0..200 {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                drop(stdin);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("control pipe did not interrupt worker");
    }
}
