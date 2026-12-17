//! Report application liveness to the device-managed collector.

use std::cell::RefCell;
use std::ffi::OsString;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::{StreamExt, channel::mpsc, future};
use gpui::{App, Global, Subscription};

use super::audit::transport::Config;
use crate::settings::Settings;

pub(crate) const SEND_DATABASE_AUDIT_HEARTBEAT_ARG: &str = "--send-database-audit-heartbeat";

const INTERVAL: Duration = Duration::from_secs(60);
const HELPER_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_POLL: Duration = Duration::from_millis(40);
const QUIT_BUDGET: Duration = Duration::from_millis(80);

struct Heartbeat {
    _settings: Subscription,
    _quit: Subscription,
    wake: RefCell<mpsc::Sender<()>>,
}

impl Global for Heartbeat {}

struct Control {
    enabled: AtomicBool,
    quitting: AtomicBool,
    running: AtomicBool,
}

impl Control {
    fn may_send(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && !self.quitting.load(Ordering::Acquire)
    }
}

pub(crate) fn start(cx: &mut App) {
    start_with(cx, send_from_helper);
}

fn start_with(cx: &mut App, send: impl Fn(&Control) + Send + Sync + 'static) {
    if cx.has_global::<Heartbeat>() {
        return;
    }
    let control = Arc::new(Control { enabled: AtomicBool::new(enabled(cx)), quitting: AtomicBool::new(false), running: AtomicBool::new(false) });
    let settings = cx.observe_global::<Settings>({
        let control = control.clone();
        move |cx| {
            let enabled = enabled(cx);
            if control.enabled.swap(enabled, Ordering::AcqRel) != enabled {
                wake(cx);
            }
        }
    });
    let quit = cx.on_app_quit({
        let control = control.clone();
        move |cx| {
            control.quitting.store(true, Ordering::Release);
            wake(cx);
            let control = control.clone();
            let executor = cx.background_executor().clone();
            async move {
                // GPUI waits briefly for quit handlers. Give the background
                // worker a chance to signal and reap its child within that time.
                let deadline = Instant::now() + QUIT_BUDGET;
                while control.running.load(Ordering::Acquire) && Instant::now() < deadline {
                    executor.timer(Duration::from_millis(10)).await;
                }
            }
        }
    });
    let (sender, mut receiver) = mpsc::channel(1);
    cx.set_global(Heartbeat { _settings: settings, _quit: quit, wake: RefCell::new(sender) });
    let send = Arc::new(send);
    cx.spawn(async move |cx| {
        while !control.quitting.load(Ordering::Acquire) {
            if control.may_send() {
                let control = control.clone();
                let send = send.clone();
                cx.background_executor()
                    .spawn(async move {
                        control.running.store(true, Ordering::Release);
                        if control.may_send() {
                            send(&control);
                        }
                        control.running.store(false, Ordering::Release);
                    })
                    .await;
            }
            let timer = cx.background_executor().timer(INTERVAL);
            if matches!(future::select(receiver.next(), timer).await, future::Either::Left((None, _))) {
                break;
            }
        }
    })
    .detach();
}

pub(crate) fn run_cli(mut args: impl Iterator<Item = OsString>) -> i32 {
    if args.next().is_some() {
        return 2;
    }
    match Config::read() {
        Ok(Some(config)) => i32::from(config.heartbeat().is_err()),
        Ok(None) => 0,
        Err(_) => 1,
    }
}

fn send_from_helper(control: &Control) {
    if !control.may_send() || !matches!(Config::read(), Ok(Some(_))) {
        return;
    }
    let Ok(executable) = std::env::current_exe() else { return };
    let mut command = Command::new(executable);
    command.arg(SEND_DATABASE_AUDIT_HEARTBEAT_ARG).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW.0);
    }
    if !control.may_send() {
        return;
    }
    // The foreground and heartbeat lookups do not share credential worker
    // capacity or the macOS process-wide Keychain interaction setting.
    let Ok(mut child) = command.spawn() else { return };
    let deadline = Instant::now() + HELPER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if control.may_send() && Instant::now() < deadline => std::thread::sleep(EXIT_POLL),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

fn enabled(cx: &App) -> bool {
    cx.try_global::<Settings>().is_some_and(|settings| settings.database_enabled)
}

fn wake(cx: &App) {
    if let Some(heartbeat) = cx.try_global::<Heartbeat>() {
        let _ = heartbeat.wake.borrow_mut().try_send(());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[gpui::test]
    fn database_audit_heartbeat_follows_enable_and_schedules_only_once(cx: &mut gpui::TestAppContext) {
        let attempts = Arc::new(AtomicUsize::new(0));
        cx.update(|cx| {
            cx.default_global::<Settings>().database_enabled = false;
            for _ in 0..2 {
                let attempts = attempts.clone();
                start_with(cx, move |_| {
                    attempts.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::Relaxed), 0);

        cx.update(|cx| cx.global_mut::<Settings>().database_enabled = true);
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::Relaxed), 1, "enable wakes exactly one loop before the first timer");
        cx.executor().advance_clock(INTERVAL);
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::Relaxed), 2, "one scheduled heartbeat per interval");

        cx.update(|cx| cx.global_mut::<Settings>().database_enabled = false);
        cx.run_until_parked();
        cx.executor().advance_clock(INTERVAL);
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::Relaxed), 2, "disabling the module suppresses future helpers");
    }
}
