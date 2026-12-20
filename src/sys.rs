//! Windows process niceties: lower priority, keep the PC awake while a job runs.

#[cfg(windows)]
pub fn lower_priority() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS};
    unsafe {
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

/// Call on the thread that stays alive during the job; `false` releases the request.
#[cfg(windows)]
pub fn keep_awake(on: bool) {
    use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
    unsafe {
        SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS });
    }
}

#[cfg(not(windows))]
pub fn lower_priority() {}
#[cfg(not(windows))]
pub fn keep_awake(_on: bool) {}

/// Free bytes on the volume that holds `path` (a drive or a UNC share); `None` when unknown.
#[cfg(windows)]
pub fn free_space(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    // GetDiskFreeSpaceExW wants a directory; a UNC share needs a trailing backslash.
    if wide.last() != Some(&(b'\\' as u16)) {
        wide.push(b'\\' as u16);
    }
    wide.push(0);
    let mut free: u64 = 0;
    let (mut total, mut total_free) = (0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) };
    (ok != 0).then_some(free)
}
#[cfg(not(windows))]
pub fn free_space(_path: &std::path::Path) -> Option<u64> {
    None
}

/// Local time as (minutes since midnight, day of week 0 = Sunday); the schedule is in local hours.
#[cfg(windows)]
pub fn local_clock() -> (u32, u32) {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    (t.wHour as u32 * 60 + t.wMinute as u32, t.wDayOfWeek as u32)
}
#[cfg(not(windows))]
pub fn local_clock() -> (u32, u32) {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    (((secs % 86400) / 60) as u32, ((secs / 86400 + 4) % 7) as u32)
}
