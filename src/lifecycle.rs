//! Supervisor policy is pure. The worker only reports facts; no retry loops in drivers.
use serde::{Deserialize, Serialize};
use std::io;
use std::time::Duration;
// A stop can encounter one outstanding EP0 request and one final release.
// Reserve time for PTY cleanup and process exit before the GUI fallback.
pub const STOP_LIMIT: Duration = Duration::from_secs(3);
pub const CONTROL_MS: u32 = 500;
pub const GRACE: Duration = Duration::from_millis(1200);
const _: () = assert!(GRACE.as_millis() + 2 * CONTROL_MS as u128 + 700 <= STOP_LIMIT.as_millis());
pub const PREFIX: &str = "[SESSION3] ";
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Phase {
    #[default]
    Idle,
    Preparing,
    Listening,
    Connecting,
    Authenticating,
    Active,
    Closing,
    Recovering,
    Failed,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum End {
    Stopped,
    Peer,
    Shell,
    Missing,
    Transport,
    Timeout,
    Authentication,
    Permission,
    Protocol,
    ShellFailed,
    Configuration,
    Worker,
}
impl End {
    pub fn from_io(err: &io::Error) -> Self {
        use io::ErrorKind::*;
        match err.kind() {
            PermissionDenied => Self::Permission,
            InvalidData => Self::Protocol,
            InvalidInput | AddrInUse => Self::Configuration,
            NotFound | WouldBlock => Self::Missing,
            TimedOut => Self::Timeout,
            UnexpectedEof => Self::Transport,
            _ => Self::Transport,
        }
    }
    pub fn normal(self) -> bool {
        matches!(self, Self::Stopped | Self::Peer | Self::Shell)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub id: u64,
    pub phase: Phase,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub end: Option<End>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub proxy: Option<bool>,
    pub message: String,
}
pub fn emit(phase: Phase, end: Option<End>, proxy: Option<bool>, message: impl Into<String>) {
    let id = std::env::var("TAUTOG_SESSION")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_default();
    let ev = Event {
        id,
        phase,
        end,
        proxy,
        message: message.into(),
    };
    eprintln!("{PREFIX}{}", serde_json::to_string(&ev).unwrap());
}

#[cfg(feature = "gui")]
#[derive(Default)]
pub struct SessionSupervisor {
    pub phase: Phase,
    pub id: u64,
    pub failures: u8,
    backoff: u8,
    server: bool,
    pub retry: Option<std::time::Instant>,
}
#[cfg(feature = "gui")]
impl SessionSupervisor {
    pub fn start(&mut self, server: bool) -> u64 {
        if self.phase != Phase::Recovering {
            self.failures = 0;
            self.backoff = 0;
        }
        self.server = server;
        self.id = self.id.wrapping_add(1);
        self.phase = Phase::Preparing;
        self.retry = None;
        self.id
    }
    pub fn observe(&mut self, e: &Event) -> bool {
        if e.id != self.id
            || matches!(
                self.phase,
                Phase::Idle | Phase::Failed | Phase::Recovering | Phase::Closing
            )
        {
            return false;
        }
        self.phase = e.phase;
        if e.phase == Phase::Active {
            self.backoff = 0;
            self.failures = 0;
        }
        true
    }
    pub fn finish(&mut self, id: u64, reason: End) -> Option<Duration> {
        if self.id != id || matches!(self.phase, Phase::Idle | Phase::Failed | Phase::Recovering) {
            return None;
        }
        if reason == End::Authentication {
            self.failures += 1;
        }
        self.retry = None;
        if !self.server
            || self.failures >= 5
            || matches!(
                reason,
                End::Permission
                    | End::Protocol
                    | End::Stopped
                    | End::Configuration
                    | End::ShellFailed
                    | End::Worker
            )
        {
            self.phase = if reason.normal() {
                Phase::Idle
            } else {
                Phase::Failed
            };
            return None;
        }
        let wait = if reason.normal() {
            Duration::from_millis(150)
        } else {
            let secs = [1, 2, 4, 8, 15][self.backoff as usize];
            self.backoff = (self.backoff + 1).min(4);
            Duration::from_secs(secs)
        };
        self.phase = Phase::Recovering;
        self.retry = Some(std::time::Instant::now() + wait);
        Some(wait)
    }
    pub fn stop(&mut self) {
        self.id = self.id.wrapping_add(1);
        self.retry = None;
        self.phase = Phase::Idle;
    }
    pub fn recovering(&self) -> bool {
        self.phase == Phase::Recovering
    }
}
#[cfg(all(test, feature = "gui"))]
mod tests {
    use super::*;
    #[test]
    fn retry_budget_and_cancellation() {
        let mut m = SessionSupervisor::default();
        for n in [1, 2, 4, 8, 15, 15] {
            let id = m.start(true);
            assert_eq!(m.finish(id, End::Transport), Some(Duration::from_secs(n)));
        }
        let id = m.start(true);
        m.stop();
        assert!(m.finish(id, End::Transport).is_none());
        assert!(m.retry.is_none());
        for n in 1..=5 {
            let id = m.start(true);
            assert_eq!(m.finish(id, End::Authentication).is_some(), n < 5);
        }
        assert_eq!(m.phase, Phase::Failed);
        for reason in [
            End::Permission,
            End::Protocol,
            End::ShellFailed,
            End::Stopped,
        ] {
            let id = m.start(true);
            assert!(m.finish(id, reason).is_none());
        }
        let id = m.start(false);
        assert!(m.finish(id, End::Peer).is_none());
    }
    #[test]
    fn thousand_sessions_ignore_late_events() {
        let mut m = SessionSupervisor::default();
        for _ in 0..1000 {
            let id = m.start(true);
            let mut e = Event {
                id: id - 1,
                phase: Phase::Active,
                end: None,
                proxy: None,
                message: String::new(),
            };
            assert!(!m.observe(&e));
            e.id = id;
            assert!(m.observe(&e));
            assert!(m.finish(id, End::Peer).is_some());
            assert!(!m.observe(&e));
        }
    }
}
