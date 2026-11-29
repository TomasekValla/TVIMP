//! Small OS helpers: background priority for analysis threads, console-less child processes, and finding
//! ffprobe / ffmpeg.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

/// Lowers the calling thread to background priority (Windows: also low I/O priority), so library analysis only uses
/// what nobody else wants.
pub fn background_thread() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

/// Lowers the calling thread one step below normal: helpers of the UI (cover decoding, the visualizer) never take
/// time from the sound, which runs above normal.
pub fn below_normal_thread() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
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
