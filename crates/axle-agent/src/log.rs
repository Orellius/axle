//! Append-only log in `~/Library/Logs/axle/agent.log`. axle never deletes or rotates it.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

/// Local time as `2026-11-25 23:50:51.123`.
pub fn timestamp() -> String {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::gettimeofday(&mut tv, std::ptr::null_mut());
        let t = tv.tv_sec;
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        tv.tv_usec / 1000
    )
}

pub fn log(msg: &str) {
    let line = format!("{} [{}] {}\n", timestamp(), std::process::id(), msg);
    let _g = LOCK.lock();
    let dir = axle_proto::paths::log_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("agent.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
    eprint!("{line}");
}

#[macro_export]
macro_rules! logf {
    ($($t:tt)*) => { $crate::log::log(&format!($($t)*)) };
}
