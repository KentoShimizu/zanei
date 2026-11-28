//! The Mach host clock that audio buffers are stamped with.

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

pub(crate) fn now() -> u64 {
    // SAFETY: takes no arguments and only reads the clock.
    unsafe { mach_absolute_time() }
}

/// Converts host clock ticks to nanoseconds (Apple silicon ticks are 125/3 ns, Intel's 1 ns).
pub(crate) fn nanos(ticks: u64) -> u64 {
    let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
    // SAFETY: `info` is a valid, writable timebase for the duration of the call, which fails
    // only for a null pointer.
    unsafe { mach_timebase_info(&raw mut info) };
    let nanos = u128::from(ticks) * u128::from(info.numer) / u128::from(info.denom.max(1));
    u64::try_from(nanos).unwrap_or(u64::MAX)
}
