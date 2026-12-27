//! What keeps the audio on time on a small or busy computer. Both are best effort: without the rights for them the
//! bridge runs as an ordinary program.

/// The calling thread goes before all ordinary ones. It sleeps nearly all the time, so nothing starves.
/// Needs CAP_SYS_NICE. Programs started from it are ordinary again.
pub fn prioritize_audio_thread() -> bool {
    let priority: libc::c_int = 5; // all of the kernel's struct sched_param
    // SAFETY: the pointer is valid for the call; 0 is the calling thread. Not through libc: musl refuses it always.
    unsafe { libc::syscall(libc::SYS_sched_setscheduler, 0, libc::SCHED_RR | libc::SCHED_RESET_ON_FORK, &priority) == 0 }
}

/// Pages in use are never swapped out. Only if the memory that may be locked is unlimited: with a limit, later
/// allocations would fail.
pub fn keep_in_memory() -> bool {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: limit is valid for the call to fill in; mlockall takes flags only.
    unsafe {
        libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) == 0
            && limit.rlim_cur == libc::RLIM_INFINITY
            && libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT) == 0
    }
}
