//! Independent stop, desktop and terminal channels. Closing the parent's
//! stop writer wakes the worker even if either data channel is saturated.
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::process::{Child, Command};
const FLAG: &str = "TAUTOG_GUI_PIPE";

pub struct Port {
    pub input: PipeReader,
    pub output: PipeWriter,
}
pub fn ports() -> io::Result<(Port, Port)> {
    let (a, b) = io::pipe()?;
    let (c, d) = io::pipe()?;
    Ok((
        Port {
            input: a,
            output: d,
        },
        Port {
            input: c,
            output: b,
        },
    ))
}

pub fn spawn(command: &mut Command, pin: &[u8]) -> io::Result<(Child, PipeWriter, Port)> {
    let (reader, writer) = io::pipe()?;
    let (local, peer) = ports()?;
    command.env(FLAG, "1");
    #[cfg(unix)]
    let ids = {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        let fds = [
            reader.as_raw_fd(),
            peer.input.as_raw_fd(),
            peer.output.as_raw_fd(),
        ];
        // Clear CLOEXEC only inside the child, for this one spawn.
        unsafe {
            command.pre_exec(move || {
                for fd in fds {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        fds.map(|fd| fd as u64)
    };
    let mut child = command.spawn()?;
    let setup = (|| -> io::Result<()> {
        #[cfg(windows)]
        let ids = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::{
                Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle},
                System::Threading::GetCurrentProcess,
            };
            let mut ids = [0u64; 3];
            let handles = [
                reader.as_raw_handle(),
                peer.input.as_raw_handle(),
                peer.output.as_raw_handle(),
            ];
            for (slot, handle) in ids.iter_mut().zip(handles) {
                let mut other = std::ptr::null_mut();
                if unsafe {
                    DuplicateHandle(
                        GetCurrentProcess(),
                        handle,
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
                *slot = other as u64;
            }
            ids
        };
        let stdin = child.stdin.as_mut().unwrap();
        for id in ids {
            stdin.write_all(&id.to_le_bytes())?;
        }
        stdin.write_all(pin)
    })();
    if let Err(e) = setup {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok((child, writer, local))
}

pub struct StopReader {
    pub stop: PipeReader,
    pub desktop: Port,
}
impl StopReader {
    pub fn receive() -> io::Result<Option<Self>> {
        if std::env::var_os(FLAG).is_none() {
            return Ok(None);
        }
        let mut ids = [0usize; 3];
        for i in 0..3 {
            let mut bytes = [0; 8];
            io::stdin().lock().read_exact(&mut bytes)?;
            let id = u64::from_le_bytes(bytes) as usize;
            if id < 3 || ids[..i].contains(&id) {
                return Err(io::Error::other("无效的通信管道"));
            }
            #[cfg(unix)]
            if id > i32::MAX as usize
                || unsafe { libc::fcntl(id as i32, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
            {
                return Err(io::Error::other("无效的通信管道"));
            }
            ids[i] = id;
        }
        // Each raw descriptor/handle above is owned only by this worker.
        #[cfg(unix)]
        let (stop, input, output) = unsafe {
            use std::os::fd::FromRawFd;
            (
                PipeReader::from_raw_fd(ids[0] as _),
                PipeReader::from_raw_fd(ids[1] as _),
                PipeWriter::from_raw_fd(ids[2] as _),
            )
        };
        #[cfg(windows)]
        let (stop, input, output) = unsafe {
            use std::os::windows::io::FromRawHandle;
            (
                PipeReader::from_raw_handle(ids[0] as _),
                PipeReader::from_raw_handle(ids[1] as _),
                PipeWriter::from_raw_handle(ids[2] as _),
            )
        };
        Ok(Some(Self {
            stop,
            desktop: Port { input, output },
        }))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn child_wait() {
        if let Some(mut reader) = StopReader::receive().unwrap() {
            let mut pin = [0; 6];
            io::stdin().read_exact(&mut pin).unwrap();
            assert_eq!(&pin, b"012345");
            println!("PIPE_READY");
            reader.desktop.input.read_exact(&mut pin).unwrap();
            reader.desktop.output.write_all(&pin).unwrap();
            assert_eq!(reader.stop.read(&mut pin).unwrap(), 0);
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
        let (mut child, stop, mut port) = spawn(&mut command, b"012345").unwrap();
        let mut out = io::BufReader::new(child.stdout.take().unwrap());
        let ready = out
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .any(|x| x.contains("PIPE_READY"));
        assert!(ready);
        port.output.write_all(b"desk07").unwrap();
        let mut echo = [0; 6];
        port.input.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"desk07");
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
