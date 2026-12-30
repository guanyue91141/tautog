//! Ownership of Wi-Fi setup and of the S2 used as the public gateway.
use super::{App, Context, io, thread};
use crate::public::{self, WifiDone};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use zeroize::Zeroize;

pub(super) struct WifiTask {
    cancel: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<io::Result<WifiDone>>>,
}

impl WifiTask {
    fn new(run: impl FnOnce(&AtomicBool) -> io::Result<WifiDone> + Send + 'static) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let worker = thread::spawn(move || run(&flag));
        Self {
            cancel,
            worker: Some(worker),
        }
    }

    pub(super) fn finished(&self) -> bool {
        self.worker.as_ref().is_some_and(|h| h.is_finished())
    }

    pub(super) fn finish(mut self) -> io::Result<WifiDone> {
        self.worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| io::Error::other("配网线程已退出"))?
    }
}

impl Drop for WifiTask {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.cancel.store(true, Ordering::Release);
            let _ = worker.join();
        }
    }
}

type Restore = Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>;

pub(super) struct PublicBoard {
    usage: public::BoardUse,
    restore: Restore,
    releasing: Option<thread::JoinHandle<io::Result<()>>>,
}

impl Default for PublicBoard {
    fn default() -> Self {
        Self {
            usage: public::BoardUse::default(),
            restore: Arc::new(public::stop_board),
            releasing: None,
        }
    }
}

impl PublicBoard {
    pub(super) fn acquire(&mut self, serial: &str) {
        debug_assert!(self.releasing.is_none());
        self.usage.acquire(serial);
    }

    pub(super) fn releasing(&self) -> bool {
        self.releasing.is_some()
    }

    pub(super) fn release(&mut self) {
        if let Some(serial) = self.usage.serial().map(str::to_owned) {
            self.usage = public::BoardUse::default();
            let restore = self.restore.clone();
            self.releasing = Some(thread::spawn(move || restore(&serial)));
        }
    }

    pub(super) fn poll(&mut self) -> Option<io::Result<()>> {
        if !self.releasing.as_ref()?.is_finished() {
            return None;
        }
        Some(self.join())
    }

    fn join(&mut self) -> io::Result<()> {
        self.releasing
            .take()
            .unwrap()
            .join()
            .map_err(|_| io::Error::other("板卡恢复线程已退出"))?
    }

    fn close(&mut self) {
        let result = if self.releasing() {
            self.join()
        } else if let Some(serial) = self.usage.serial() {
            (self.restore)(serial)
        } else {
            return;
        };
        if let Err(error) = result {
            eprintln!("板卡恢复配对失败 · {error}");
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Join the child and any setup worker before reopening their USB handle.
        if self.public_board.usage.serial().is_some() || self.wifi_job.is_some() {
            self.transfer.close();
            drop(self.job.take());
            drop(self.wifi_job.take());
        }
        self.public_board.close();
        self.wifi_pass.zeroize();
        self.key_hex.zeroize();
    }
}

pub(super) enum WifiAction {
    Scan,
    Join,
    Forget,
}

impl App {
    pub(super) fn uses_public_client(&self) -> bool {
        self.public_cfg.active && !self.cfg.server
    }

    pub(super) fn public_client_ready(&self) -> bool {
        self.host_job.is_none() && public::valid_name(&self.host_name) && self.public_cfg.has_key()
    }

    pub(super) fn clear_networks(&mut self) {
        self.aps.clear();
        self.wifi_ssid.clear();
        self.wifi_pass.zeroize();
    }

    pub(super) fn clear_hosts(&mut self) {
        // A directory lookup may still be running on the previous key.
        self.host_job = None;
        self.hosts.clear();
        self.host_name.clear();
    }

    pub(super) fn change_role(&mut self, server: bool, ctx: &Context) {
        if self.cfg.server == server {
            return;
        }
        self.cfg.server = server;
        if self.public_cfg.active {
            self.public_board.release();
            self.init_mode(ctx);
        }
    }

    pub(super) fn save_public(&mut self, next: public::Settings) -> bool {
        match next.save() {
            Ok(()) => {
                self.public_cfg = next;
                true
            }
            Err(e) => {
                self.note(format!("公网设置保存失败 · {e}"), true);
                false
            }
        }
    }

    pub(super) fn start_wifi(&mut self, action: WifiAction) {
        if !self.idle() || self.usb_scan.is_some() {
            return;
        }
        let serial = self.cfg.board.clone();
        let ssid = self.wifi_ssid.clone();
        let mut pass = if matches!(action, WifiAction::Join) {
            std::mem::take(&mut self.wifi_pass)
        } else {
            String::new()
        };
        let usage = self.public_board.usage.clone();
        self.wifi_job = Some(WifiTask::new(move |cancel| {
            let check = || {
                if cancel.load(Ordering::Acquire) {
                    Err(io::ErrorKind::ConnectionAborted.into())
                } else {
                    Ok(())
                }
            };
            let result = match action {
                WifiAction::Scan => public::scan_board(&serial, &usage, &check),
                WifiAction::Join => public::join_board(&serial, &ssid, &pass, &usage, &check),
                WifiAction::Forget => public::forget_board(&serial, &usage, &check),
            };
            pass.zeroize();
            result
        }));
        self.note("正在处理板卡 Wi-Fi 请求…", false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::{Config, Msg, Session, SettingsFile};
    use crate::lifecycle::End;
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    const SERIAL: &str = "001122334455";

    fn gateway() -> (App, mpsc::Receiver<String>) {
        let mut app = App::from_config(Config::default());
        app.cfg.wireless = true;
        app.cfg.server = true;
        app.public_cfg.active = true;
        app.cfg.board = SERIAL.into();
        app.next_scan = Instant::now() + Duration::from_secs(60);
        app.discover_usb = |_| panic!("unexpected USB scan");
        let (tx, rx) = mpsc::channel();
        app.public_board.restore = Arc::new(move |serial| {
            tx.send(serial.to_owned()).unwrap();
            Ok(())
        });
        (app, rx)
    }

    #[test]
    fn a_broken_public_file_blocks_autosave_discovery_and_mcp_startup() {
        let ctx = Context::default();
        let mut cfg = Config::default();
        cfg.board = SERIAL.to_owned();
        let app = App::startup_with(&ctx, Ok(cfg), || Err(io::ErrorKind::InvalidData.into()));
        assert!(matches!(app.load_error, Some((SettingsFile::Public, _))));
        assert_eq!(app.cfg.board, SERIAL);
        assert!(app.scan.is_none() && app.usb_scan.is_none() && app.job.is_none());
        assert!(app.log.is_empty());
    }

    #[test]
    fn public_client_uses_local_network_and_discards_stale_results() {
        let ctx = Context::default();
        let mut cfg = Config::default();
        cfg.server = false;
        let mut settings = public::Settings::default();
        settings.active = true;
        let mut app = App::startup_with(&ctx, Ok(cfg), || Ok(settings));
        assert!(app.uses_public_client() && app.usb_scan.is_none() && app.scan.is_none());
        app.discover_usb = |_| panic!("unexpected USB scan");
        app.refresh(&ctx);
        assert!(app.status.contains("私钥") && app.host_job.is_none());
        app.public_cfg.set_key(&"07".repeat(32)).unwrap();
        let (tx, rx) = mpsc::channel();
        app.host_job = Some(rx);
        tx.send(Ok(vec!["lab".into()])).unwrap();
        app.poll_with(&ctx, |_| panic!("unexpected persistence"));
        assert!(app.usb_scan.is_none() && app.public_client_ready());
        assert_eq!(app.selected_target(), "lab");
        let (tx, rx) = mpsc::channel();
        app.host_job = Some(rx);
        tx.send(Ok(vec!["other".into(), "third".into()])).unwrap();
        app.poll_public_jobs(&ctx);
        assert_eq!(app.selected_target(), "");
        app.host_name = "other".into();
        let (tx, rx) = mpsc::channel();
        app.host_job = Some(rx);
        app.clear_hosts();
        assert!(tx.send(Ok(vec!["old".into()])).is_err());
        assert!(!app.public_client_ready());
    }

    #[test]
    fn an_untouched_board_is_never_stopped() {
        let (app, rx) = gateway();
        drop(app);
        assert!(rx.recv().is_err());

        let (mut app, rx) = gateway();
        app.wifi_ssid = "test".into();
        app.wifi_pass = "short".into();
        app.start_wifi(WifiAction::Join);
        assert!(app.wifi_job.is_some());
        drop(app);
        assert!(rx.recv().is_err());
    }

    #[test]
    fn restore_the_original_serial_on_board_role_and_window_changes() {
        let ctx = Context::default();
        for action in 0..3 {
            let (mut app, rx) = gateway();
            app.public_board.acquire(SERIAL);
            app.wifi_ssid = "test".into();
            app.wifi_pass = "transient".into();
            match action {
                0 => app.select_board("112233445566".into()),
                1 => app.change_role(false, &ctx),
                _ => {}
            }
            if action < 2 {
                assert!(app.public_board.releasing() && !app.idle());
                assert!(app.wifi_pass.is_empty() && app.wifi_ssid.is_empty());
            }
            drop(app);
            assert_eq!(rx.recv().unwrap(), SERIAL);
            assert!(rx.recv().is_err());
        }
    }

    #[test]
    fn closing_or_cancelling_setup_joins_the_worker_before_restore() {
        for explicit in [false, true] {
            let (mut app, rx) = gateway();
            let done = Arc::new(AtomicBool::new(false));
            let completed = done.clone();
            let stop = app.public_board.restore.clone();
            app.public_board.restore = Arc::new(move |serial| {
                assert!(done.load(Ordering::Acquire));
                stop(serial)
            });
            let usage = app.public_board.usage.clone();
            app.wifi_job = Some(WifiTask::new(move |flag| {
                usage.acquire(SERIAL);
                let start = Instant::now();
                while !flag.load(Ordering::Acquire) {
                    assert!(start.elapsed() < Duration::from_secs(3));
                    thread::yield_now();
                }
                completed.store(true, Ordering::Release);
                Err(io::ErrorKind::ConnectionAborted.into())
            }));
            if explicit {
                app.start_stop(&Context::default());
            }
            drop(app);
            assert_eq!(rx.recv().unwrap(), SERIAL);
            assert!(rx.recv().is_err());
        }
    }

    #[test]
    fn retries_keep_the_board_until_stop_or_terminal_failure() {
        let ctx = Context::default();
        for reason in [End::Transport, End::Configuration, End::Stopped] {
            let (mut app, rx) = gateway();
            app.public_board.acquire(SERIAL);
            let (job, tx) = Session::finished_worker(app.supervisor.start(true), true);
            app.job = Some(job);
            if reason == End::Stopped {
                app.start_stop(&ctx);
            }
            tx.send(Msg::Exit(reason, "exit".into())).unwrap();
            app.poll_with(&ctx, |_| panic!("unexpected persistence"));
            assert!(app.job.is_none());
            if reason == End::Transport {
                assert!(app.supervisor.recovering() && !app.public_board.releasing());
                assert!(rx.try_recv().is_err());
                app.start_stop(&ctx);
            }
            assert!(app.public_board.releasing() && !app.supervisor.recovering());
            drop(app);
            assert_eq!(rx.recv().unwrap(), SERIAL);
            assert!(rx.recv().is_err());
        }
    }

    #[test]
    fn restore_failure_is_reported_to_the_operator() {
        let (mut app, _) = gateway();
        app.public_board.restore = Arc::new(|_| Err(io::Error::other("test failure")));
        app.public_board.acquire(SERIAL);
        app.public_board.release();
        let ctx = Context::default();
        let start = Instant::now();
        while app.public_board.releasing() {
            app.poll_public_jobs(&ctx);
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::yield_now();
        }
        assert!(app.error && app.status.contains("test failure"));
    }
}
