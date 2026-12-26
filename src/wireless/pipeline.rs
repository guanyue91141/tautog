//! The backend owns all OS request storage until cancellation has completed.
//! This queue owns delivery order. A failed refill is never allowed to roll
//! back an already completed read.
use super::{READ_SIZE, ReadBlock};
use std::io;

#[derive(Clone, Debug)]
pub(super) struct Fault(io::ErrorKind, Option<i32>, String);
impl Fault {
    pub fn capture(e: &io::Error) -> Self {
        // read_exact/write_all retry Interrupted without consulting cancellation.
        // A latched fault is terminal for this generation, even after stop().
        if e.kind() == io::ErrorKind::Interrupted {
            return Self(
                io::ErrorKind::ConnectionAborted,
                None,
                format!("USB 请求被中断：{e}"),
            );
        }
        Self(e.kind(), e.raw_os_error(), e.to_string())
    }
    pub fn error(&self) -> io::Error {
        match self.1 {
            Some(n) => io::Error::from_raw_os_error(n),
            None => io::Error::new(self.0, self.2.clone()),
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub(super) enum Action {
    Submit(usize),
    Complete(usize),
}
#[derive(Default)]
pub(super) struct Pipeline {
    head: usize,
    started: bool,
    fault: Option<Fault>,
    submitted: u64,
    completed: u64,
    short: u64,
    empty: u64,
}
impl Pipeline {
    pub fn read(
        &mut self,
        data: &mut ReadBlock,
        mut run: impl FnMut(Action, &mut ReadBlock) -> io::Result<usize>,
    ) -> io::Result<usize> {
        if let Some(f) = &self.fault {
            return Err(f.error());
        }
        let mut ready = None;
        let result = (|| {
            if !self.started {
                for i in 0..2 {
                    run(Action::Submit(i), data)?;
                    self.submitted += 1;
                }
                self.started = true;
            }
            let index = self.head;
            let len = run(Action::Complete(index), data)?;
            if len > READ_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "USB 读取长度异常",
                ));
            }
            self.completed += 1;
            self.short += u64::from(len < READ_SIZE);
            self.empty += u64::from(len == 0);
            self.head ^= 1;
            ready = Some(len);
            run(Action::Submit(index), data)?;
            self.submitted += 1;
            Ok(len)
        })();
        if let Err(e) = &result {
            self.fault = Some(Fault::capture(e));
            if let Some(n) = ready
                && n > 0
            {
                return Ok(n);
            }
        }
        result
    }
    pub fn summary(&self) -> String {
        format!(
            "USB IN 提交 {} 完成 {} 短读 {} 空包 {} 未消费 {} 故障 {}",
            self.submitted,
            self.completed,
            self.short,
            self.empty,
            self.submitted - self.completed,
            self.fault.is_some() as u8
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completed_bytes_before_refill_error() {
        let mut p = Pipeline::default();
        let mut b = Box::new([0; READ_SIZE]);
        let mut count = 0;
        let n = p
            .read(&mut b, |action, out| match action {
                Action::Submit(_) => {
                    count += 1;
                    if count == 3 {
                        Err(io::Error::from_raw_os_error(12))
                    } else {
                        Ok(0)
                    }
                }
                Action::Complete(0) => {
                    out[..5].copy_from_slice(b"hello");
                    Ok(5)
                }
                _ => panic!(),
            })
            .unwrap();
        assert_eq!(&b[..n], b"hello");
        for _ in 0..2 {
            assert_eq!(
                p.read(&mut b, |_, _| panic!()).unwrap_err().raw_os_error(),
                Some(12)
            );
        }
    }
    #[test]
    fn partial_start_and_order() {
        let mut b = Box::new([0; READ_SIZE]);
        let mut p = Pipeline::default();
        assert!(
            p.read(&mut b, |a, _| match a {
                Action::Submit(0) => Ok(0),
                _ => Err(io::Error::other("submit")),
            })
            .is_err()
        );
        assert!(p.read(&mut b, |_, _| panic!()).is_err());
        let mut p = Pipeline::default();
        for i in 0..1000 {
            let n = p
                .read(&mut b, |a, _| match a {
                    Action::Submit(_) => Ok(0),
                    Action::Complete(j) => {
                        assert_eq!(j, i % 2);
                        Ok(i % 3)
                    }
                })
                .unwrap();
            assert_eq!(n, i % 3);
        }
    }
}
