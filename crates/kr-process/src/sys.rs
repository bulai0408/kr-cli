#[cfg(target_os = "macos")]
pub use mac::*;
#[cfg(not(target_os = "macos"))]
pub use other::*;

#[cfg(target_os = "macos")]
mod mac {
    use crate::Identity;

    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PGRP_ONLY: u32 = 2;
    const PROC_PPID_ONLY: u32 = 6;
    /// `PROC_PIDUNIQIDENTIFIERINFO` from XNU's `sys/proc_info.h` (private in the SDK).
    const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

    const PROC_PIDFDVNODEINFO: libc::c_int = 1;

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
    pub fn signal(pid: u32, version: i32, signal: libc::c_int) -> bool {
        let Some(send) = signal_with_token() else {
            return true;
        };
        let mut token: AuditToken = [0, 0, 0, 0, 0, pid, 0, version as u32];
        // SAFETY: the token is readable and of the right size.
        matches!(unsafe { send(&mut token, signal) }, 0 | libc::EPERM)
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

    /// `struct proc_fileinfo` and `struct vnode_fdinfo`.
    #[repr(C)]
    struct VnodeFdInfo {
        _open_flags: u32,
        _status: u32,
        offset: libc::off_t,
        _kind: i32,
        _guard_flags: u32,
        vnode: libc::vnode_info,
    }

    fn files(pid: libc::c_int) -> Vec<libc::proc_fdinfo> {
        const LIST: libc::c_int = libc::PROC_PIDLISTFDS;
        // SAFETY: a null buffer asks for the size needed.
        let size = unsafe { libc::proc_pidinfo(pid, LIST, 0, std::ptr::null_mut(), 0) };
        let count = usize::try_from(size).unwrap_or(0) / size_of::<libc::proc_fdinfo>();
        if count == 0 {
            return Vec::new();
        }
        let empty = || libc::proc_fdinfo {
            proc_fd: -1,
            proc_fdtype: 0,
        };
        let mut files: Vec<_> = std::iter::repeat_with(empty).take(count + 8).collect();
        let size = libc::c_int::try_from(size_of_val(&files[..])).unwrap_or(0);
        // SAFETY: the buffer is writable and `size` bytes long.
        let got = unsafe { libc::proc_pidinfo(pid, LIST, 0, files.as_mut_ptr().cast(), size) };
        files.truncate(usize::try_from(got).unwrap_or(0) / size_of::<libc::proc_fdinfo>());
        files
    }

    /// The processes that have this file open at this position.
    pub fn with_file_at(dev: u64, ino: u64, position: u64) -> Vec<u32> {
        const SIZE: libc::c_int = size_of::<VnodeFdInfo>() as libc::c_int;
        let is_it = |pid: libc::c_int, file: &libc::proc_fdinfo| {
            if file.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                return false;
            }
            // SAFETY: plain data; all zeros is a valid value.
            let mut info: VnodeFdInfo = unsafe { std::mem::zeroed() };
            let buffer = (&mut info as *mut VnodeFdInfo).cast();
            // SAFETY: the buffer is a writable vnode_fdinfo.
            let got = unsafe {
                libc::proc_pidfdinfo(pid, file.proc_fd, PROC_PIDFDVNODEINFO, buffer, SIZE)
            };
            let stat = &info.vnode.vi_stat;
            // `dev_t` has 32 bits.
            got == SIZE
                && u64::try_from(info.offset) == Ok(position)
                && (stat.vst_ino, stat.vst_dev) == (ino, dev as u32)
        };
        let all = list(PROC_ALL_PIDS, 0).into_iter();
        all.filter(|pid| {
            let pid = libc::c_int::try_from(*pid).unwrap_or(0);
            files(pid).iter().any(|file| is_it(pid, file))
        })
        .collect()
    }

    pub fn name(pid: u32) -> Option<String> {
        let mut name = [0u8; 64];
        let pid = libc::c_int::try_from(pid).ok()?;
        // SAFETY: the buffer is writable and as long as it says.
        let n = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
        let n = usize::try_from(n).ok().filter(|n| *n > 0)?;
        Some(String::from_utf8_lossy(name.get(..n)?).into_owned())
    }

    pub fn children(pid: u32) -> Vec<u32> {
        list(PROC_PPID_ONLY, pid)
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

    use crate::Identity;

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

    /// Not written for Linux, where nothing depends on it.
    pub fn with_file_at(_dev: u64, _ino: u64, _position: u64) -> Vec<u32> {
        Vec::new()
    }

    pub fn name(pid: u32) -> Option<String> {
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        Some(name.trim_end().to_owned())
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

    /// Not written for Linux, where nothing depends on it.
    pub fn signal(_pid: u32, _version: i32, _signal: libc::c_int) -> bool {
        true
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
    fn started(pid: u32) -> Option<u64> {
        field(pid, 19)
    }
}
