//! Clean graceful shutdown for `SIGTERM`, `SIGINT`, and the Menu Bar `Quit Axle` action.
//!
//! Safety invariants:
//! - `SIGTERM` / Menu Bar `Quit Axle` cancels active batches (`stop::request`), waits briefly
//!   for any active `ActivationLease`/`Foreground` to drop and restore focus + cursor, releases
//!   any held-input marker (`stop::release_recorded`), restores all Ghost Displays
//!   (`ghost_display::restore_all_on_stop`), stops all `SCStream` watchers, tears down the
//!   overlay and `NSStatusItem` on the main AppKit thread, removes the owned unix socket, and
//!   exits with code `0` — matching launchd's `KeepAlive: { SuccessfulExit: false }` so Axle
//!   stays quit instead of respawning.
//! - `SIGKILL` (`kill -9`) cannot be caught and exits non-zero, preserving M4 crash-recovery
//!   respawn + `stop::release_recorded()` on next launch.
//! - The POSIX signal handler itself is 100% async-signal-safe (writes 1 byte to a self-pipe).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::{
    ghost_display, ghost_pip, logf, menubar, overlay, stop, stream_watch, ui, watch_me, watcher,
};

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static OWNED_SOCKET: Mutex<Option<PathBuf>> = Mutex::new(None);

/// True once clean shutdown has been initiated (`SIGTERM`, `SIGINT`, or Menu Bar `Quit Axle`).
/// Used by `act::act()` to refuse new batches on already-open connections during teardown.
pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::SeqCst)
}

/// Pure admission check for starting a new `act` batch.
pub(crate) fn can_start_act_batch(shutting_down: bool) -> bool {
    !shutting_down
}

extern "C" fn on_term_signal(_sig: libc::c_int) {
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = b'Q';
        unsafe {
            let _ = libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

/// Record the socket path bound by this agent so clean shutdown removes it.
pub fn mark_socket_owned(path: PathBuf) {
    *OWNED_SOCKET.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
}

/// Install async-signal-safe `SIGTERM` and `SIGINT` handlers backed by a self-pipe watcher thread.
pub fn install_signal_handlers() {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        logf!("shutdown: failed to create signal self-pipe");
        return;
    }
    let (rd, wr) = (fds[0], fds[1]);
    // Non-blocking write end so a flood of signals can never deadlock inside the signal handler.
    unsafe {
        let flags = libc::fcntl(wr, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(wr, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        libc::fcntl(rd, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(wr, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    SIGNAL_PIPE_WR.store(wr, Ordering::Release);
    unsafe {
        libc::signal(libc::SIGTERM, on_term_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term_signal as *const () as libc::sighandler_t);
    }
    std::thread::spawn(move || {
        let mut buf = [0u8; 16];
        loop {
            let n = unsafe { libc::read(rd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                perform_clean_shutdown("SIGTERM/SIGINT");
                return;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return;
            }
            return;
        }
    });
}

/// Trigger clean shutdown from the main AppKit thread (e.g. Menu Bar `Quit Axle`) without
/// blocking the main run loop while waiting for an active batch's `on_main` callbacks.
pub fn spawn_clean_shutdown(reason: &'static str) {
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || perform_clean_shutdown(reason));
}

/// Unconditionally try-acquire and HOLD `lock` (up to `cap`) so any active batch or grant
/// prompt finishes unwinding its `Foreground` / `ActivationLease` AND no new batch can start
/// during teardown.
fn acquire_lock_bounded<T>(lock: &Mutex<T>, cap: Duration) -> Option<MutexGuard<'_, T>> {
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if start.elapsed() >= cap {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Run the full deterministic teardown sequence and exit with status `0`.
pub fn perform_clean_shutdown(reason: &str) {
    if SHUTTING_DOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    logf!("shutdown: clean exit requested ({reason})");
    // Immediately unlink our owned unix socket so no new client can connect mid-teardown.
    if let Some(sock_path) = OWNED_SOCKET.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = std::fs::remove_file(&sock_path);
    }
    // Stop any active "Watch Me" workflow recording tap and join its resolver thread cleanly.
    watch_me::shutdown();
    // Cancel any active reactive watchers before draining ACT_LOCK so waiting batches wake fast.
    let cancelled_watchers = watcher::cancel_all();
    if cancelled_watchers > 0 {
        logf!("shutdown: cancelled {cancelled_watchers} active watcher(s)");
    }
    // Cancel any active act batch or armed script.
    let _ = stop::request(reason);
    // Unconditionally try-acquire and HOLD `ACT_LOCK` across teardown so any active batch (or
    // grant prompt / batch edge) finishes unwinding `ActivationLease` and no new batch can slip in.
    let _act_guard = acquire_lock_bounded(&stop::ACT_LOCK, Duration::from_millis(1200));
    logf!("shutdown: act lock acquired={}", _act_guard.is_some());
    // Belt-and-suspenders: release any recorded held modifiers/button if still present.
    stop::release_recorded();
    // Tear down Ghost PiP preview worker & panel cleanly before restoring Ghost Displays.
    ghost_pip::teardown_sync();
    // Restore every Ghost Display window BEFORE tearing down virtual displays.
    let restored = ghost_display::restore_all_on_stop(reason);
    if restored > 0 {
        logf!("shutdown: restored {restored} ghost-display window(s)");
    }
    // Stop any running SCStream watchers cleanly.
    stream_watch::stop_all();
    // Tear down Ghost PiP panel, AppKit overlay windows, and Menu Bar NSStatusItem on main thread.
    let (tx, rx) = mpsc::channel();
    ui::on_main(Box::new(move || {
        ghost_pip::teardown_on_main();
        overlay::teardown_on_main();
        menubar::teardown_on_main();
        let _ = tx.send(());
    }));
    let _ = rx.recv_timeout(Duration::from_millis(600));
    logf!("shutdown: exiting with code 0 ({reason})");
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn shutting_down_gate_rejects_new_batches_and_lock_acquisition_drains() {
        assert!(can_start_act_batch(false));
        assert!(!can_start_act_batch(true));

        // Uncontended lock is acquired immediately and held until drop.
        let m = Arc::new(Mutex::new(()));
        {
            let g = acquire_lock_bounded(&m, Duration::from_millis(200));
            assert!(g.is_some());
            assert!(m.try_lock().is_err(), "guard must remain held across teardown");
        }

        // Contended lock drains once worker releases it before cap.
        let m2 = Arc::clone(&m);
        let (locked_tx, locked_rx) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _h = m2.lock().unwrap();
            let _ = locked_tx.send(());
            std::thread::sleep(Duration::from_millis(45));
        });
        locked_rx.recv().unwrap();
        let g2 = acquire_lock_bounded(&m, Duration::from_millis(500));
        assert!(g2.is_some(), "shutdown must wait for active batch lock to drain");
        drop(g2);
        let _ = holder.join();

        // Lock held beyond cap returns None cleanly instead of hanging forever.
        let _stuck = m.lock().unwrap();
        assert!(acquire_lock_bounded(&m, Duration::from_millis(40)).is_none());
    }
}
