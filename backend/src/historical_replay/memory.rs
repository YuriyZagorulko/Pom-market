//! Process memory as the allocator sees it, and returning what it retains to the OS.
//!
//! A replay builds its decision audit, journal and report in memory and frees all of it
//! when the job ends. The system allocator keeps most of those freed pages in its arenas
//! for reuse, so the resident set stays near the job's peak. The worker's memory guard
//! reads the resident set, which made the next job start at the previous job's peak.
//! [`release_retained_memory`] hands the free pages back; the guard then measures live
//! memory again. It releases nothing that is in use.

/// Resident set and allocator totals, in bytes. The allocator figures are zero where the
/// platform does not report them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapUsage {
    pub rss_bytes: u64,
    /// Allocated and not freed (arena and mmapped chunks).
    pub in_use_bytes: u64,
    /// Freed by the program and still held by the allocator.
    pub free_bytes: u64,
    /// Of `in_use_bytes`, served by separate mappings (large allocations).
    pub mmapped_bytes: u64,
}

impl HeapUsage {
    pub fn read() -> Self {
        let rss_bytes = super::progress::process_rss_bytes().unwrap_or(0);
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            // SAFETY: `mallinfo2` only reads allocator statistics.
            let info = unsafe { libc::mallinfo2() };
            Self {
                rss_bytes,
                in_use_bytes: (info.uordblks + info.hblkhd) as u64,
                free_bytes: info.fordblks as u64,
                mmapped_bytes: info.hblkhd as u64,
            }
        }
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        {
            Self {
                rss_bytes,
                ..Self::default()
            }
        }
    }
}

/// Returns free heap pages to the operating system. Safe to call at any time; a no-op
/// where the allocator has no such call. Returns the resident set before and after.
pub fn release_retained_memory() -> (u64, u64) {
    let before = super::progress::process_rss_bytes().unwrap_or(0);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `malloc_trim` releases only memory the allocator holds as free.
        unsafe {
            libc::malloc_trim(0);
        }
    }
    let after = super::progress::process_rss_bytes().unwrap_or(0);
    (before, after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freed_memory_is_returned_and_live_memory_is_kept() {
        // Many small allocations, as a replay's audit is: freed, they stay in the arena.
        let live: Vec<Vec<u8>> = (0..2_000).map(|i| vec![i as u8; 1_024]).collect();
        let before = HeapUsage::read();
        let garbage: Vec<Vec<u8>> = (0..200_000).map(|i| vec![i as u8; 512]).collect();
        let held = HeapUsage::read();
        drop(garbage);
        let (_, _) = release_retained_memory();
        let after = HeapUsage::read();
        assert!(live.iter().enumerate().all(|(i, block)| block[0] == i as u8));
        if cfg!(all(target_os = "linux", target_env = "gnu")) {
            assert!(held.in_use_bytes >= before.in_use_bytes + 90 * 1024 * 1024);
            // Other tests allocate concurrently, so only the order of magnitude is checked.
            assert!(
                after.rss_bytes + 50 * 1024 * 1024 < held.rss_bytes,
                "rss {} -> {}",
                held.rss_bytes,
                after.rss_bytes
            );
            assert!(after.in_use_bytes + 90 * 1024 * 1024 <= held.in_use_bytes);
        }
    }
}
