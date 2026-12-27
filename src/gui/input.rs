//! A per-session, nonblocking UI producer and a single pipe writer.
//! Keep byte order (including bracketed paste), with room for control input
//! even when the ordinary paste budget has been exhausted.
use std::{
    collections::VecDeque,
    io::Write,
    sync::{Arc, Condvar, Mutex},
};

const TEXT_LIMIT: usize = 8 * 1024 * 1024;
const INTERRUPTS: usize = 64;
const REPLIES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum InputError {
    Full,
    Closed,
}
impl InputError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Full => "终端输入缓冲区已满，本次输入未发送",
            Self::Closed => "终端输入通道已关闭",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Interrupt,
    Reply,
}

#[derive(Default)]
struct Pending {
    // Adjacent bytes of the same kind share a run. Separate accounting
    // prevents a burst of cursor replies from taking the interrupt reserve.
    runs: VecDeque<(Kind, VecDeque<u8>)>,
    used: [usize; 3],
    closed: bool,
}
#[derive(Clone, Default)]
pub struct Input(
    Arc<(Mutex<Pending>, Condvar)>,
    pub(super) Arc<Mutex<super::console::Console>>,
);

impl Input {
    pub fn keys(&self, bytes: &[u8]) -> Result<(), InputError> {
        let mut console = self.1.lock().unwrap();
        if bytes != [3] && console.shared && (console.ready() || console.running_agent()) {
            console.notice = "共享时请使用下方命令框，Ctrl+C 可中断".into();
            return Ok(());
        }
        self.enqueue(
            bytes,
            if bytes == [3] {
                Kind::Interrupt
            } else {
                Kind::Text
            },
        )?;
        if !bytes.is_empty() {
            let submitted = !bytes.starts_with(b"\x1b[200~")
                && (bytes.contains(&b'\r') || bytes.contains(&b'\n'));
            console.interactive(bytes == [3], submitted);
        }
        Ok(())
    }
    pub(super) fn submit(&self, data: &[u8]) -> Result<(), InputError> {
        self.enqueue(data, Kind::Text)
    }
    pub fn reply(&self, bytes: &[u8]) -> Result<(), InputError> {
        self.enqueue(bytes, Kind::Reply)
    }
    fn enqueue(&self, bytes: &[u8], kind: Kind) -> Result<(), InputError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let limit = match kind {
            Kind::Text => TEXT_LIMIT,
            Kind::Interrupt => INTERRUPTS,
            Kind::Reply => REPLIES,
        };
        let (lock, ready) = &*self.0;
        let mut queue = lock.lock().unwrap();
        if queue.closed {
            return Err(InputError::Closed);
        }
        if bytes.len() > limit - queue.used[kind as usize] {
            return Err(InputError::Full);
        }
        queue.used[kind as usize] += bytes.len();
        if let Some((last, data)) = queue.runs.back_mut()
            && *last == kind
        {
            data.extend(bytes);
        } else {
            queue.runs.push_back((kind, bytes.to_vec().into()));
        }
        ready.notify_one();
        Ok(())
    }
    pub fn close(&self) {
        let (lock, ready) = &*self.0;
        let mut queue = lock.lock().unwrap();
        queue.closed = true;
        queue.runs.clear();
        ready.notify_one();
    }

    pub fn forward(&self, mut pipe: impl Write) {
        let (lock, ready) = &*self.0;
        let mut chunk = Vec::with_capacity(1024);
        loop {
            let mut queue = lock.lock().unwrap();
            while !queue.closed && queue.runs.is_empty() {
                queue = ready.wait(queue).unwrap();
            }
            if queue.closed {
                return;
            }
            let (kind, bytes) = queue.runs.front_mut().unwrap();
            let idx = *kind as usize;
            let n = bytes.len().min(1024);
            chunk.clear();
            chunk.extend(bytes.drain(..n));
            if bytes.is_empty() {
                queue.runs.pop_front();
            }
            queue.used[idx] -= n;
            drop(queue);
            if pipe.write_all(&chunk).is_err() {
                self.close();
                return;
            }
        }
    }
    #[cfg(test)]
    pub fn snapshot(&self) -> Vec<u8> {
        self.0
            .0
            .lock()
            .unwrap()
            .runs
            .iter()
            .flat_map(|(_, v)| v.iter().copied())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_discards_queued_paste() {
        let tx = Input::default();
        tx.keys(&[1; 4096]).unwrap();
        tx.close();
        let mut out = Vec::new();
        tx.forward(&mut out);
        assert!(out.is_empty());
        assert_eq!(tx.keys(b"x"), Err(InputError::Closed));
    }
    #[test]
    fn control_space_survives_full_paste() {
        let tx = Input::default();
        tx.keys(&vec![1; TEXT_LIMIT]).unwrap();
        assert_eq!(tx.keys(b"more"), Err(InputError::Full));
        tx.reply(&vec![0; REPLIES - 5]).unwrap();
        tx.keys(&[3]).unwrap();
        tx.reply(b"reply").unwrap();
        assert!(tx.snapshot().ends_with(b"\x03reply"));
        assert_eq!(
            tx.reply(&vec![0; REPLIES + INTERRUPTS]),
            Err(InputError::Full)
        );
    }
}
