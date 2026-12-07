//! Realtime helpers.

/// Keeps every page in RAM so a page fault never stalls an audio thread.
pub fn lock_memory() {
    #[cfg(unix)]
    unsafe {
        if libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) != 0 {
            log::warn!(
                "cannot lock memory ({}); audio may glitch under memory pressure",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// SCHED_FIFO at `priority` for the calling thread.
pub fn set_realtime(priority: u8) {
    if let Err(e) = inferno_aoip::utils::set_current_thread_realtime(priority) {
        log::warn!("cannot get realtime priority {priority} ({e:?})");
    }
}

/// Pins the calling thread to one CPU core.
pub fn pin_to_core(core: usize) {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(core, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            log::warn!(
                "cannot pin to core {core} ({})",
                std::io::Error::last_os_error()
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = core;
}
