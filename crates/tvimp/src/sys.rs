//! Small OS helpers: background priority for analysis threads, console-less child processes, and finding
//! ffprobe / ffmpeg.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

/// What the system calls the place deleted files go to, and "show me the folder".
pub const BIN: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };
pub const SHOW_FOLDER: &str = if cfg!(windows) { "Open in Explorer" } else { "Open in the file manager" };

/// Linux gives every thread its own nice value: 0 as usual, 19 only what nobody else wants.
#[cfg(target_os = "linux")]
fn nice(n: i32) {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, n);
    }
}

#[cfg(target_os = "linux")]
fn local_time() -> libc::tm {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let t = libc::time(std::ptr::null_mut());
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

/// Minutes east of UTC, now.
#[cfg(target_os = "linux")]
pub fn tz_minutes() -> i32 {
    (local_time().tm_gmtoff / 60) as i32
}

/// Now, as the trash writes it: 2026-01-31T18:05:00 (local time).
#[cfg(target_os = "linux")]
pub fn local_stamp() -> String {
    let t = local_time();
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", t.tm_year + 1900, t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec)
}

#[cfg(windows)]
pub fn local_stamp() -> String {
    // SAFETY: only fills and returns a plain struct.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn local_stamp() -> String {
    String::new()
}

/// Lowers the calling thread to background priority (Windows: also low I/O priority), so library analysis only uses
/// what nobody else wants.
pub fn background_thread() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    #[cfg(target_os = "linux")]
    nice(19);
}

/// Lowers the calling thread one step below normal: helpers of the UI (cover decoding, the visualizer) never take
/// time from the sound, which runs above normal.
pub fn below_normal_thread() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    #[cfg(target_os = "linux")]
    nice(5);
}

/// Number of analysis workers: about 80 % of the logical cores, never all of them (unless there is only one).
pub fn worker_count() -> usize {
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    if n <= 1 {
        return 1;
    }
    ((n as f64 * 0.8).floor() as usize).clamp(1, n - 1)
}

/// A command that opens no console window and runs at idle priority.
pub fn quiet(program: &std::path::Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
        c.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);
    }
    c.stdin(std::process::Stdio::null());
    c
}

fn find_tool(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    // next to TVIMP first (a bundled copy), then PATH
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        let p = dir.join(&exe);
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(&exe)).find(|p| p.is_file()))
}

pub fn ffprobe() -> Option<&'static PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| find_tool("ffprobe")).as_ref()
}

pub fn ffmpeg() -> Option<&'static PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| find_tool("ffmpeg")).as_ref()
}

/// Runs a quiet command and returns stdout when it exits successfully (stdout capped at `max` bytes).
pub fn run_capture(mut cmd: Command, max: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut out = Vec::new();
    let mut stdout = child.stdout.take()?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() + n > max {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) => break,
        }
    }
    child.wait().ok().filter(|s| s.success()).map(|_| out)
}
