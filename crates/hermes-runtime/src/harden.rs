//! Process-level protections that the operating system enforces.

/// Keep other processes of the same user, such as commands and code the model runs, from reading
/// this process's environment and memory through `/proc`. Child processes are not affected.
/// Linux only; it also turns off core dumps of this process.
pub fn hide_process_from_peers() {
    #[cfg(target_os = "linux")]
    // SAFETY: `PR_SET_DUMPABLE` takes an integer and touches no memory of ours.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

/// Limit the private memory of the calling process. An allocation beyond it fails, which ends
/// the process. Only Linux counts all private memory here: on Windows the parent sets the limit
/// with a job object, and macOS has no equivalent.
#[cfg(any(windows, feature = "embedded-python"))]
pub(crate) fn limit_own_memory(bytes: u64) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid `rlimit` for both calls.
        unsafe {
            if libc::getrlimit(libc::RLIMIT_DATA, &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // A stricter limit set from outside stays.
            limit.rlim_cur = limit.rlim_cur.min(bytes as libc::rlim_t);
            limit.rlim_max = limit.rlim_cur;
            if libc::setrlimit(libc::RLIMIT_DATA, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = bytes;
    Ok(())
}
