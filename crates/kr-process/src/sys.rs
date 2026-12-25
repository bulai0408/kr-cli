#[cfg(target_os = "macos")]
pub use mac::*;
#[cfg(not(target_os = "macos"))]
pub use other::*;

#[cfg(target_os = "macos")]
mod mac {
    use crate::{Identity, Sent};

    const PROC_PGRP_ONLY: u32 = 2;
    const PROC_PPID_ONLY: u32 = 6;
    /// `PROC_PIDUNIQIDENTIFIERINFO` from XNU's `sys/proc_info.h` (private in the SDK).
    const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

    /// `struct proc_uniqidentifierinfo`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UniqueIds {
        uuid: [u8; 16],
        unique_id: u64,
        parent_unique_id: u64,
        id_version: i32,
        original_parent_id_version: i32,
        reserved: [u64; 2],
    }

    /// Of any user's process.
    pub fn identity(pid: u32) -> Option<Identity> {
        // SAFETY: plain data; all zeros is a valid value.
        let mut ids: UniqueIds = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<UniqueIds>() as libc::c_int;
        // SAFETY: the buffer is a properly sized, writable proc_uniqidentifierinfo.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                PROC_PIDUNIQIDENTIFIERINFO,
                0,
                (&mut ids as *mut UniqueIds).cast(),
                size,
            )
        };
        (n == size).then_some(Identity {
            unique: ids.unique_id,
            parent: ids.parent_unique_id,
            version: ids.id_version,
        })
    }

    /// `audit_token_t` from `<mach/message.h>`. The kernel reads only the process ID and its
    /// version from it (`proc_find_audit_token` in `bsd/kern/kern_proc.c`).
    type AuditToken = [u32; 8];
    type SignalWithToken = unsafe extern "C" fn(*mut AuditToken, libc::c_int) -> libc::c_int;

    /// `proc_signal_with_audittoken` from `<libproc.h>`. Looked up, because it is missing before
    /// macOS 14.4 (xnu-10063), where kr would not start at all were it linked.
    fn signal_with_token() -> Option<SignalWithToken> {
        static FOUND: std::sync::OnceLock<Option<SignalWithToken>> = std::sync::OnceLock::new();
        *FOUND.get_or_init(|| {
            let name = c"proc_signal_with_audittoken";
            // SAFETY: plain dlsym(3) with a C string.
            let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
            // SAFETY: the header declares it with this type.
            (!found.is_null()).then(|| unsafe {
                std::mem::transmute::<*mut libc::c_void, SignalWithToken>(found)
            })
        })
    }

    /// The kernel finds the process by ID and version and signals that very one
    /// (`psignal_by_audit_token` in `bsd/kern/proc_info.c`).
    pub fn signal(pid: u32, version: i32, signal: libc::c_int) -> Sent {
        let Some(send) = signal_with_token() else {
            return Sent::Unsupported;
        };
        let mut token: AuditToken = [0, 0, 0, 0, 0, pid, 0, version as u32];
        // SAFETY: the token is readable and of the right size.
        match unsafe { send(&mut token, signal) } {
            0 => Sent::Yes,
            libc::EPERM => Sent::NotAllowed,
            _ => Sent::NotThere,
        }
    }

    /// The user whose process this is.
    #[cfg(test)]
    pub fn user(pid: u32) -> Option<u32> {
        kinfo(pid).map(|info| info.user)
    }

    /// Names the time since the system started; the unique IDs begin again with each.
    pub fn boot() -> Option<String> {
        let mut text = [0u8; 64];
        let mut size = text.len();
        // SAFETY: the name is a C string, and the buffer is writable and `size` bytes long.
        let done = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                text.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        let text = std::ffi::CStr::from_bytes_until_nul(&text).ok()?;
        done.then(|| text.to_str().ok().map(str::to_owned))?
    }

    fn list(kind: u32, arg: u32) -> Vec<u32> {
        // SAFETY: a null buffer asks for the size needed.
        let bytes = unsafe { libc::proc_listpids(kind, arg, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0 as libc::pid_t; bytes as usize / 4 + 32];
        let size = libc::c_int::try_from(buf.len() * 4).unwrap_or(libc::c_int::MAX);
        // SAFETY: the buffer is writable and `size` bytes long.
        let bytes = unsafe { libc::proc_listpids(kind, arg, buf.as_mut_ptr().cast(), size) };
        if bytes <= 0 {
            return Vec::new();
        }
        buf.truncate(bytes as usize / 4);
        buf.into_iter()
            .filter(|p| *p > 0)
            .filter_map(|p| u32::try_from(p).ok())
            .collect()
    }

    pub fn group(pgid: u32) -> Vec<u32> {
        list(PROC_PGRP_ONLY, pgid)
    }

    pub fn children(pid: u32) -> Vec<u32> {
        list(PROC_PPID_ONLY, pid)
    }

    /// Parts of `struct kinfo_proc` from `<sys/sysctl.h>`, at their places.
    #[repr(C)]
    struct KinfoProc {
        started: libc::timeval,
        _pointers: [u64; 2],
        _flags: i32,
        state: u8,
        _until_user: [u8; 383],
        user: u32,
        _rest: [u8; 224],
    }
    const _: () = assert!(std::mem::size_of::<KinfoProc>() == 648);
    /// `SZOMB` from `<sys/proc.h>`.
    const ZOMBIE: u8 = 5;

    /// Not `proc_pidinfo(PROC_PIDTBSDINFO)`, which says nothing about processes of other
    /// users. The start time is the same.
    fn kinfo(pid: u32) -> Option<KinfoProc> {
        let mut name = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PID,
            libc::c_int::try_from(pid).ok()?,
        ];
        // SAFETY: plain data; all zeros is a valid value.
        let mut info: KinfoProc = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<KinfoProc>();
        // SAFETY: the name has four parts, and the buffer is writable and `size` bytes long.
        let done = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                4,
                (&mut info as *mut KinfoProc).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        let there = done && size == std::mem::size_of::<KinfoProc>() && info.state != ZOMBIE;
        there.then_some(info)
    }

    pub fn started(pid: u32) -> Option<u64> {
        let started = kinfo(pid)?.started;
        Some(started.tv_sec as u64 * 1_000_000 + started.tv_usec as u64)
    }

    pub fn cpu(pid: u32) -> Option<u64> {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: the buffer is a properly sized, writable proc_taskinfo.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        let ticks = u128::from(info.pti_total_user + info.pti_total_system);
        let (numer, denom) = timebase();
        (n == size).then(|| u64::try_from(ticks * numer / denom).unwrap_or(u64::MAX))
    }

    /// `mach_timebase_info_data_t` from `<mach/mach_time.h>`; declared here because
    /// libc's binding is deprecated in favour of a whole crate for one call.
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }

    /// Mach ticks to nanoseconds: 125/3 on Apple silicon, 1/1 on Intel.
    fn timebase() -> (u128, u128) {
        static TIMEBASE: std::sync::OnceLock<(u128, u128)> = std::sync::OnceLock::new();
        *TIMEBASE.get_or_init(|| {
            let mut info = Timebase { numer: 0, denom: 0 };
            // SAFETY: writes the struct it is given.
            let ok = unsafe { mach_timebase_info(&mut info) } == 0;
            if ok && info.numer > 0 && info.denom > 0 {
                (u128::from(info.numer), u128::from(info.denom))
            } else {
                (1, 1)
            }
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod other {
    //! /proc on Linux, enough to read there.

    use crate::{Identity, Sent};

    fn stat(pid: u32) -> Option<Vec<String>> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = text.rsplit_once(')')?.1;
        Some(rest.split_whitespace().map(str::to_owned).collect())
    }

    fn all() -> Vec<u32> {
        std::fs::read_dir("/proc")
            .map(|d| {
                d.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Field `n` of /proc/<pid>/stat, counting from the state as field 0.
    fn field(pid: u32, n: usize) -> Option<u64> {
        stat(pid)?.get(n)?.parse().ok()
    }

    pub fn group(pgid: u32) -> Vec<u32> {
        all()
            .into_iter()
            .filter(|p| field(*p, 2) == Some(u64::from(pgid)))
            .collect()
    }

    pub fn children(pid: u32) -> Vec<u32> {
        all()
            .into_iter()
            .filter(|p| field(*p, 1) == Some(u64::from(pid)))
            .collect()
    }

    /// Linux has no unique process IDs. A process ID and its start time name one process as
    /// well, but not who forked a process that was adopted.
    pub fn identity(pid: u32) -> Option<Identity> {
        let unique = |pid: u32| Some((started(pid)? << 22) | u64::from(pid));
        let parent = u32::try_from(field(pid, 1)?).ok()?;
        Some(Identity {
            unique: unique(pid)?,
            parent: unique(parent).filter(|_| parent > 1).unwrap_or(1),
            version: 0,
        })
    }

    pub fn boot() -> Option<String> {
        None
    }

    /// Not written for Linux, where nothing depends on it.
    pub fn signal(_pid: u32, _version: i32, _signal: libc::c_int) -> Sent {
        Sent::Unsupported
    }

    /// utime + stime, clock ticks converted to nanoseconds.
    pub fn cpu(pid: u32) -> Option<u64> {
        // SAFETY: plain sysconf(3).
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
            .ok()
            .filter(|h| *h > 0)?;
        Some((field(pid, 11)? + field(pid, 12)?).saturating_mul(1_000_000_000 / hz))
    }

    /// proc(5) field 22, starttime.
    pub fn started(pid: u32) -> Option<u64> {
        field(pid, 19)
    }
}
