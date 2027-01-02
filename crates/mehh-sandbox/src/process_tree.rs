//! OS-native process tree containment and termination helpers shared across
//! shell tools and stdio MCP transports.

use std::time::Duration;

use tokio::process::Child;

/// Returns `true` when `pid` refers to a live process (or cannot be confirmed dead).
/// On Unix, sends signal `0` via `kill(pid, 0)` and treats only `ESRCH` (`3`) as dead.
/// On Windows, opens the process with `PROCESS_QUERY_LIMITED_INFORMATION` and checks
/// `GetExitCodeProcess == STILL_ACTIVE` (treating `ERROR_ACCESS_DENIED` as alive).
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        const ESRCH: i32 = 3;
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: signal `0` performs a liveness/permission check without delivering a signal.
        let rc = unsafe { unix_kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(ESRCH)
    }
    #[cfg(windows)]
    {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_ACCESS_DENIED: i32 = 5;
        if pid == 0 || (pid & 3) != 0 {
            return false;
        }
        // SAFETY: `OpenProcess` takes a PID and returns a process handle or null on failure.
        let handle = unsafe {
            crate::backend::windows::OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
        };
        if handle.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
        }
        let mut exit_code: u32 = 0;
        // SAFETY: `handle` is a valid non-null process handle returned by `OpenProcess`.
        let ok = unsafe { crate::backend::windows::GetExitCodeProcess(handle, &mut exit_code) };
        // SAFETY: `handle` is owned exclusively by this function and closed exactly once.
        let _ = unsafe { crate::backend::windows::CloseHandle(handle) };
        if ok == 0 {
            return true;
        }
        exit_code == STILL_ACTIVE
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::num::NonZeroUsize;

    use crate::backend::windows::{
        AssignProcessToJobObject, CloseHandle, CreateJobObjectW,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    /// RAII handle for a Windows Job Object configured with `KILL_ON_JOB_CLOSE`.
    /// Stored as `NonZeroUsize` so the guard remains `Send` across Tokio awaits.
    pub(super) struct WindowsJobHandle {
        handle: Option<NonZeroUsize>,
    }

    impl WindowsJobHandle {
        pub(super) fn assign_process(raw_handle: *mut c_void) -> Option<Self> {
            if raw_handle.is_null() {
                return None;
            }
            // SAFETY: Passing null pointers creates an anonymous private Job Object; null return is checked below.
            let job_raw = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            let job_nz = NonZeroUsize::new(job_raw as usize)?;
            let job = Self {
                handle: Some(job_nz),
            };
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `job_raw` is a valid Job handle and `info` has exact matching repr(C) struct layout and size.
            let set_ok = unsafe {
                SetInformationJobObject(
                    job_raw,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if set_ok == 0 {
                return None;
            }
            // SAFETY: `job_raw` is owned here and `raw_handle` comes from a live `tokio::process::Child`.
            let assign_ok = unsafe { AssignProcessToJobObject(job_raw, raw_handle) };
            if assign_ok == 0 {
                return None;
            }
            Some(job)
        }

        pub(super) fn disarm(&mut self) {
            if let Some(handle) = self.handle.take() {
                let raw = handle.get() as *mut c_void;
                let info = JobObjectExtendedLimitInformation::default();
                // SAFETY: `raw` is an owned non-null Job Object handle; resetting `limit_flags = 0`
                // clears `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` before `CloseHandle` so live processes survive.
                unsafe {
                    let _ = SetInformationJobObject(
                        raw,
                        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                        (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                        std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                    );
                    let _ = CloseHandle(raw);
                }
            }
        }

        pub(super) fn terminate_and_close(&mut self) {
            if let Some(handle) = self.handle.take() {
                let raw = handle.get() as *mut c_void;
                // SAFETY: `raw` is an owned non-null Job Object handle; `take()` ensures single close.
                unsafe {
                    let _ = TerminateJobObject(raw, 1);
                    let _ = CloseHandle(raw);
                }
            }
        }
    }

    impl Drop for WindowsJobHandle {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                let raw = handle.get() as *mut c_void;
                // SAFETY: `raw` is an owned non-null Job Object handle; `take()` ensures single close.
                unsafe {
                    let _ = CloseHandle(raw);
                }
            }
        }
    }
}

#[cfg(windows)]
const TASKKILL_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(windows)]
fn run_taskkill_sync(pid: u32) {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let taskkill_bin = std::env::var("SystemRoot")
        .map(|r| format!("{r}\\System32\\taskkill.exe"))
        .unwrap_or_else(|_| "taskkill".to_string());
    let Ok(mut child) = std::process::Command::new(taskkill_bin)
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    else {
        return;
    };
    let deadline = std::time::Instant::now() + TASKKILL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
}

#[cfg(windows)]
fn enqueue_taskkill(pid: u32) {
    use std::sync::mpsc::{self, SyncSender};
    use std::sync::OnceLock;

    static TASKKILL_TX: OnceLock<SyncSender<u32>> = OnceLock::new();
    let tx = TASKKILL_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<u32>(64);
        let _ = std::thread::Builder::new()
            .name("mehh-taskkill-worker".to_string())
            .spawn(move || {
                while let Ok(p) = rx.recv() {
                    run_taskkill_sync(p);
                }
            });
        tx
    });
    let _ = tx.try_send(pid);
}

#[cfg(unix)]
// SAFETY: `kill(pid, sig)` is the standard POSIX libc symbol taking `(i32, i32) -> i32`.
unsafe extern "C" {
    #[link_name = "kill"]
    fn unix_kill(pid: i32, sig: i32) -> i32;
}

/// Sends `SIGKILL` to the negative process-group ID when `pid` fits in `i32`.
#[cfg(unix)]
pub fn kill_pgid(pid: u32) {
    if pid > 0 && pid <= i32::MAX as u32 {
        // SAFETY: Sending SIGKILL (-pgid, 9) to a validated positive `i32` process group ID.
        unsafe {
            unix_kill(-(pid as i32), 9);
        }
    }
}

/// Kills a spawned child process and its descendants across Windows and Unix.
///
/// On Unix, passing the spawn-time PID lets `kill_pgid` clean up background
/// descendants in the process group even after the child exits
/// (`child.id() == None`). On Windows, `taskkill /T /F` is intentionally gated
/// on `child.id() == Some(pid)` to avoid terminating a recycled PID after
/// reap; post-exit descendant containment is handled by `ProcessTreeGuard`
/// (Windows Job Object).
pub async fn kill_process_tree(child: &mut Child, pid: Option<u32>) {
    #[cfg(windows)]
    if let Some(pid) = pid.filter(|&p| child.id() == Some(p)) {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let taskkill_bin = std::env::var("SystemRoot")
            .map(|r| format!("{r}\\System32\\taskkill.exe"))
            .unwrap_or_else(|_| "taskkill".to_string());
        let mut cmd = tokio::process::Command::new(taskkill_bin);
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
        let _ = tokio::time::timeout(TASKKILL_TIMEOUT, cmd.status()).await;
    }

    // Callers spawn the child in its own process group, so negative PID kills background descendants too.
    #[cfg(unix)]
    if let Some(pid) = pid {
        kill_pgid(pid);
    }

    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

/// Ensures a spawned child process tree is terminated if the owning future or
/// transport handle is dropped before orderly shutdown.
#[cfg(any(unix, windows))]
pub struct ProcessTreeGuard {
    pid: Option<u32>,
    #[cfg(windows)]
    job: Option<win_job::WindowsJobHandle>,
}

#[cfg(any(unix, windows))]
impl ProcessTreeGuard {
    /// Attaches process-tree tracking (Windows Job Object / POSIX pgid) to `child`.
    pub fn new(child: &Child) -> Self {
        let pid = child.id();
        #[cfg(windows)]
        let job = child
            .raw_handle()
            .and_then(win_job::WindowsJobHandle::assign_process);
        Self {
            pid,
            #[cfg(windows)]
            job,
        }
    }

    /// Constructs a guard holding only a fallback PID without a Windows Job Object handle (for tests).
    #[doc(hidden)]
    pub fn from_pid_only(pid: Option<u32>) -> Self {
        Self {
            pid,
            #[cfg(windows)]
            job: None,
        }
    }

    /// Reports whether a Windows Job Object handle is currently attached (for tests).
    #[cfg(windows)]
    #[doc(hidden)]
    pub fn has_windows_job(&self) -> bool {
        self.job.is_some()
    }

    /// Disarms automatic drop cleanup after normal process exit and teardown.
    pub fn disarm(&mut self) {
        self.pid = None;
        #[cfg(windows)]
        if let Some(mut job) = self.job.take() {
            job.disarm();
        }
    }

    /// Terminates the process tree in-kernel (Windows Job Object or POSIX
    /// `kill(-pgid, SIGKILL)`). Returns `Some(pid)` only when a fallback
    /// `taskkill.exe` invocation is still needed.
    pub fn try_kill_kernel(&mut self) -> Option<u32> {
        #[cfg(windows)]
        if let Some(mut job) = self.job.take() {
            job.terminate_and_close();
            self.pid = None;
            return None;
        }
        #[cfg(unix)]
        if let Some(pid) = self.pid.take() {
            kill_pgid(pid);
            return None;
        }
        self.pid.take()
    }

    /// Immediately triggers process-tree termination (detaching fallback `taskkill.exe` off the current thread).
    ///
    /// On Windows without an attached Job Object (`job: None`), skips dead or self PIDs;
    /// callers must still call [`Self::disarm`] after orderly exit/reap because a bare PID
    /// cannot detect OS PID reuse.
    pub fn kill_now(&mut self) {
        if let Some(pid) = self.try_kill_kernel() {
            #[cfg(windows)]
            {
                if pid != std::process::id() && is_pid_alive(pid) {
                    // Dispatch to bounded background worker so Drop never blocks or spawns unbounded threads.
                    enqueue_taskkill(pid);
                }
            }
            #[cfg(not(windows))]
            let _ = pid;
        }
    }
}

#[cfg(any(unix, windows))]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Terminates a guarded child process tree via kernel handle first, then async fallback and wait.
#[cfg(any(unix, windows))]
pub async fn terminate_guarded_tree(child: &mut Child, guard: &mut ProcessTreeGuard) {
    let fallback_pid = guard.try_kill_kernel();
    kill_process_tree(child, fallback_pid).await;
    guard.disarm();
}
