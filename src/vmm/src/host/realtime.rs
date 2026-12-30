//! Real-time scheduling so vCPU and GPU threads cannot delay timer wakeups.
#[cfg(target_os = "macos")]
use super::clock;
use crate::{Error, Result};
use std::time::Duration;

#[cfg(target_os = "macos")]
pub fn promote(period: Duration, computation: Duration) -> Result<()> {
    let ticks = |duration| u32::try_from(clock::ticks(duration)).unwrap_or(u32::MAX);
    let policy = libc::thread_time_constraint_policy {
        period: ticks(period),
        computation: ticks(computation),
        constraint: ticks(period),
        preemptible: 1,
    };
    // SAFETY: The policy is a live local of the flavor's type and count, and
    // the port is this thread's own, which needs no reference of its own.
    let result = unsafe {
        libc::thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            libc::THREAD_TIME_CONSTRAINT_POLICY as u32,
            (&raw const policy).cast_mut().cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    match result {
        0 => Ok(()),
        code => Err(Error::Config(format!(
            "thread_policy_set failed with {code}"
        ))),
    }
}

/// Lowest `SCHED_RR` priority still preempts all normal threads.
#[cfg(target_os = "linux")]
pub fn promote(_period: Duration, _computation: Duration) -> Result<()> {
    // SAFETY: The numeric fields, including musl's extra budgets, accept zero.
    let mut parameters: libc::sched_param = unsafe { std::mem::zeroed() };
    parameters.sched_priority = 1;
    // SAFETY: The parameters are a live local.
    match unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_RR, &parameters) }
    {
        0 => Ok(()),
        code => Err(Error::Config(format!(
            "pthread_setschedparam failed with {code}"
        ))),
    }
}

#[cfg(windows)]
pub fn promote(_period: Duration, _computation: Duration) -> Result<()> {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    // SAFETY: The handle refers to the calling thread.
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } == 0 {
        return Err(Error::Config(std::io::Error::last_os_error().to_string()));
    }
    Ok(())
}
