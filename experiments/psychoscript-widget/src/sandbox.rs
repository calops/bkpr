//! Drops every system capability a widget doesn't need. Only the open stdin and stdout
//! pipes, memory and the clock stay usable.

/// Most address space the process may map, in bytes. Allocating past it aborts.
pub const ADDRESS_SPACE: u64 = 256 << 20;

/// Close every descriptor above stderr, which the process inherited by accident.
///
/// # Safety
/// Nothing in the process may own or later use a descriptor above stderr that is open now:
/// its number would soon name another file.
#[cfg(target_os = "linux")]
unsafe fn close_inherited() -> std::io::Result<()> {
    // SAFETY: plain integer arguments, and the caller vouches for the descriptors.
    match unsafe { libc::syscall(libc::SYS_close_range, 3, u32::MAX, 0) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Enter the sandbox for good. Call it before reading any untrusted input. It also closes
/// every descriptor above stderr.
///
/// Files can't be opened or looked up any more: Rune searches for system fonts, so that
/// fails instead of killing the process. Any attempt to use a socket, start or signal a
/// process, or map executable memory kills it, as does anything else not listed here.
/// Threads stay possible, because Rune compiles on one.
///
/// # Safety
/// The process may own no descriptor above stderr: call it first in `main`.
///
/// ```compile_fail,E0133
/// bkpr_widget_host::sandbox::enter().unwrap();
/// ```
#[cfg(target_os = "linux")]
pub unsafe fn enter() -> std::io::Result<()> {
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen::Dword, SeccompCmpOp::MaskedEq,
        SeccompCondition, SeccompFilter, SeccompRule,
    };
    let check = |result: libc::c_long| match result {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    };
    let limit = |resource, value| {
        let limit = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        // SAFETY: `limit` is initialized and outlives the call.
        check(unsafe { libc::setrlimit(resource, &limit) }.into())
    };
    limit(libc::RLIMIT_AS, ADDRESS_SPACE)?;
    limit(libc::RLIMIT_CORE, 0)?;
    // SAFETY: the caller owns no descriptor above stderr.
    unsafe { close_inherited()? };
    // SAFETY: plain integer arguments.
    unsafe {
        check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL).into())?;
        check(libc::prctl(libc::PR_SET_DUMPABLE, 0).into())?;
        // A second malloc arena would reserve 128 MiB of the address space.
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }

    let error = std::io::Error::other::<seccompiler::Error>;
    let backend = |why: seccompiler::BackendError| error(why.into());
    let always = Vec::new;
    let only_if = |argument, mask: libc::c_int, value: libc::c_int| {
        SeccompCondition::new(argument, Dword, MaskedEq(mask as u64), value as u64)
            .and_then(|condition| SeccompRule::new(vec![condition]))
            .map(|rule| vec![rule])
            .map_err(backend)
    };
    let mut rules = vec![
        (libc::SYS_read, always()),
        (libc::SYS_write, always()),
        (libc::SYS_mmap, only_if(2, libc::PROT_EXEC, 0)?),
        (libc::SYS_mprotect, only_if(2, libc::PROT_EXEC, 0)?),
        (libc::SYS_munmap, always()),
        (libc::SYS_mremap, always()),
        (libc::SYS_madvise, always()),
        (libc::SYS_brk, always()),
        (libc::SYS_futex, always()),
        (libc::SYS_getrandom, always()),
        (libc::SYS_clock_gettime, always()),
        (libc::SYS_sigaltstack, always()),
        (
            libc::SYS_clone,
            only_if(0, libc::CLONE_THREAD, libc::CLONE_THREAD)?,
        ),
        (libc::SYS_gettid, always()),
        (libc::SYS_getrusage, always()),
        (libc::SYS_rseq, always()),
        (libc::SYS_rt_sigaction, always()),
        (libc::SYS_rt_sigprocmask, always()),
        (libc::SYS_sched_getaffinity, always()),
        (libc::SYS_set_robust_list, always()),
        (libc::SYS_exit, always()),
        (libc::SYS_exit_group, always()),
    ];
    let arch = std::env::consts::ARCH.try_into().map_err(backend)?;
    // Each filter also sets `no_new_privs`, and the strictest answer wins.
    let install = |rules: Vec<(i64, Vec<SeccompRule>)>, mismatch, matched| {
        let filter: BpfProgram =
            SeccompFilter::new(rules.into_iter().collect(), mismatch, matched, arch)
                .and_then(TryInto::try_into)
                .map_err(backend)?;
        seccompiler::apply_filter_all_threads(&filter).map_err(error)
    };
    // `clone3` hides its flags from filters. Reported as missing, libc uses `clone`.
    // So are file lookups, which must fail without ending the process.
    let missing = [
        libc::SYS_clone3,
        libc::SYS_openat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_faccessat,
        libc::SYS_readlinkat,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_open,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_stat,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_access,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_readlink,
    ];
    rules.extend(missing.map(|call| (call, always())));
    install(
        missing.map(|call| (call, always())).to_vec(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
    )?;
    install(rules, SeccompAction::KillProcess, SeccompAction::Allow)
}

/// Files a graphics driver reads: its libraries and settings, and facts about the machine.
#[cfg(target_os = "linux")]
const DRIVER_FILES: &[&str] = &[
    "/nix/store",
    "/run/opengl-driver",
    "/usr/lib",
    "/usr/lib64",
    "/usr/share",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/vulkan",
    "/etc/egl",
    "/etc/glvnd",
    "/etc/nvidia",
    "/sys",
    "/proc/self",
    "/proc/driver",
    "/proc/sys/dev",
    "/proc/cpuinfo",
    "/proc/devices",
    "/proc/filesystems",
    "/proc/meminfo",
    "/proc/modules",
    "/proc/stat",
];

/// Leave a process only the files its graphics driver needs. Call it before starting the
/// driver, so the driver's threads are limited too. It also closes every descriptor above
/// stderr.
///
/// Nothing in the user's home, temporary or runtime directories can be opened, except
/// `cache`. Only the GPU's device files can be written, and the cache if `fill` says so.
///
/// # Safety
/// The process may own no descriptor above stderr: call it before anything opens one.
///
/// ```compile_fail,E0133
/// bkpr_widget_host::sandbox::keep_gpu_files(None, false).unwrap();
/// ```
#[cfg(target_os = "linux")]
pub unsafe fn keep_gpu_files(cache: Option<&std::path::Path>, fill: bool) -> std::io::Result<()> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetStatus, path_beneath_rules,
    };
    // SAFETY: the caller owns no descriptor above stderr.
    unsafe { close_inherited()? };
    let devices = std::fs::read_dir("/dev")?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().and_then(|name| name.to_str());
            name.is_some_and(|name| name == "dri" || name.starts_with("nvidia"))
        });
    let error = std::io::Error::other::<landlock::RulesetError>;
    // Truncation is covered from the third version on. Without that, don't run at all.
    let all = AccessFs::from_all(ABI::V3);
    let done = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(all)
        .and_then(|rules| rules.create())
        .and_then(|rules| {
            rules.add_rules(path_beneath_rules(
                DRIVER_FILES,
                AccessFs::from_read(ABI::V3),
            ))
        })
        .and_then(|rules| {
            let access = match fill {
                true => all,
                false => AccessFs::from_read(ABI::V3),
            };
            rules.add_rules(path_beneath_rules(cache, access))
        })
        .and_then(|rules| rules.add_rules(path_beneath_rules(devices, all)))
        .and_then(|rules| rules.restrict_self())
        .map_err(error)?;
    match done.ruleset {
        RulesetStatus::FullyEnforced => Ok(()),
        _ => Err(std::io::Error::other("this kernel can't limit files")),
    }
}

/// Finish limiting a process once its graphics driver runs. Call it after
/// [`keep_gpu_files`] and before reading any untrusted input.
///
/// This is weaker than [`enter`]: the GPU's device files stay usable, so a driver bug
/// stays reachable. Sockets, new processes, and signals to, limits on or direct access to the
/// memory of other processes kill it. Shared memory, queues and semaphores that other
/// processes can open by number or name fail, as do changes to a file's mode, owner, times or
/// extended attributes. It may still signal itself, which aborting needs. This is a list of
/// what is forbidden, so calls that it doesn't name stay possible.
#[cfg(target_os = "linux")]
pub fn enter_with_gpu() -> std::io::Result<()> {
    let core = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain integer arguments, and an initialized limit that outlives its call.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        libc::prctl(libc::PR_SET_DUMPABLE, 0);
        libc::setrlimit(libc::RLIMIT_CORE, &core);
    }
    for filter in gpu_filters(std::process::id())? {
        seccompiler::apply_filter_all_threads(&filter).map_err(std::io::Error::other)?;
    }
    Ok(())
}

/// The filters of the process `own`, which uses the GPU. The strictest answer wins.
#[cfg(target_os = "linux")]
fn gpu_filters(own: u32) -> std::io::Result<Vec<seccompiler::BpfProgram>> {
    use seccompiler::{
        SeccompAction,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::{self, Eq, MaskedEq, Ne},
        SeccompCondition, SeccompFilter, SeccompRule,
    };
    let backend =
        |why: seccompiler::BackendError| std::io::Error::other(seccompiler::Error::from(why));
    let killed = [
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_open,
        libc::SYS_pidfd_getfd,
        libc::SYS_kill,
        libc::SYS_tkill,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
        libc::SYS_pidfd_send_signal,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_io_uring_setup,
        libc::SYS_userfaultfd,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_mount,
        libc::SYS_keyctl,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_fork,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_vfork,
    ];
    // Landlock covers none of these. They fail instead of killing, so that a driver can go on.
    let refused = [
        libc::SYS_shmget,
        libc::SYS_shmat,
        libc::SYS_shmdt,
        libc::SYS_shmctl,
        libc::SYS_msgget,
        libc::SYS_msgsnd,
        libc::SYS_msgrcv,
        libc::SYS_msgctl,
        libc::SYS_semget,
        libc::SYS_semop,
        libc::SYS_semtimedop,
        libc::SYS_semctl,
        libc::SYS_mq_open,
        libc::SYS_mq_unlink,
        libc::SYS_process_madvise,
        libc::SYS_process_mrelease,
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        SYS_FCHMODAT2,
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_utimensat,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_fsetxattr,
        SYS_SETXATTRAT,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
        libc::SYS_fremovexattr,
        SYS_REMOVEXATTRAT,
        SYS_FILE_SETATTR,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_chmod,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_chown,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_lchown,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_utime,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_utimes,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_futimesat,
    ];
    let only_if = |conditions: &[(u8, SeccompCmpOp, u64)]| {
        let conditions = conditions.iter().map(|(argument, is, value)| {
            SeccompCondition::new(*argument, Dword, is.clone(), *value)
        });
        let rule = conditions.collect::<Result<_, _>>();
        rule.and_then(SeccompRule::new).map_err(backend)
    };
    let own = u64::from(own);
    let mut rules: std::collections::BTreeMap<_, _> =
        killed.map(|call| (call, Vec::new())).into_iter().collect();
    let new_process = (0, MaskedEq(libc::CLONE_THREAD as u64), 0);
    rules.insert(libc::SYS_clone, vec![only_if(&[new_process])?]);
    rules.insert(libc::SYS_tgkill, vec![only_if(&[(0, Ne, own)])?]);
    // Zero is the process itself.
    let another = only_if(&[(0, Ne, 0), (0, Ne, own)])?;
    rules.insert(libc::SYS_prlimit64, vec![another]);
    // These pick who gets a descriptor's signals.
    let owner = only_if(&[(1, Eq, libc::F_SETOWN as u64)])?;
    let owner_ex = only_if(&[(1, Eq, F_SETOWN_EX)])?;
    rules.insert(libc::SYS_fcntl, vec![owner, owner_ex]);

    let arch = std::env::consts::ARCH.try_into().map_err(backend)?;
    let filter = |rules, action| {
        SeccompFilter::new(rules, SeccompAction::Allow, action, arch)
            .and_then(TryInto::try_into)
            .map_err(backend)
    };
    Ok(vec![
        // `clone3` hides its flags from filters. Reported as missing, libc uses `clone`.
        filter(
            [(libc::SYS_clone3, Vec::new())].into(),
            SeccompAction::Errno(libc::ENOSYS as u32),
        )?,
        filter(
            refused.map(|call| (call, Vec::new())).into_iter().collect(),
            SeccompAction::Errno(libc::EPERM as u32),
        )?,
        #[cfg(target_arch = "x86_64")]
        no_x32(),
        filter(rules, SeccompAction::KillProcess)?,
    ])
}

/// An `fcntl` command that libc has no name for.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) const F_SETOWN_EX: u64 = 15;

// Newer calls that libc doesn't name everywhere. Their numbers are the same on x86-64 and ARM64.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) const SYS_FCHMODAT2: i64 = 452;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) const SYS_SETXATTRAT: i64 = 463;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) const SYS_REMOVEXATTRAT: i64 = 466;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) const SYS_FILE_SETATTR: i64 = 469;

/// Kills for any call by its x32 number. Some x86-64 kernels take those too, and rules for
/// the usual numbers don't match them.
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    target_arch = "x86_64"
))]
pub(super) fn no_x32() -> seccompiler::BpfProgram {
    const X32: u32 = 0x4000_0000;
    // Linux UAPI instruction encodings. Android's libc bindings omit the BPF constants.
    const LD_W_ABS: u16 = 0x20;
    const JMP_JGE_K: u16 = 0x35;
    const RET_K: u16 = 0x06;
    let step = |code, jt, k| seccompiler::sock_filter { code, jt, jf: 0, k };
    vec![
        step(LD_W_ABS, 0, 0),
        step(JMP_JGE_K, 1, X32),
        step(RET_K, 0, libc::SECCOMP_RET_ALLOW),
        step(RET_K, 0, libc::SECCOMP_RET_KILL_PROCESS),
    ]
}

/// Always fails, as [`enter`] does here.
///
/// # Safety
/// None here; it matches the Linux function.
#[cfg(not(target_os = "linux"))]
pub unsafe fn keep_gpu_files(_cache: Option<&std::path::Path>, _fill: bool) -> std::io::Result<()> {
    unsupported()
}

/// Always fails, as [`enter`] does here.
#[cfg(not(target_os = "linux"))]
pub fn enter_with_gpu() -> std::io::Result<()> {
    unsupported()
}

/// Always fails: there is no sandbox for this system yet, so no script may run.
///
/// # Safety
/// None here; it matches the Linux function.
#[cfg(not(target_os = "linux"))]
pub unsafe fn enter() -> std::io::Result<()> {
    unsupported()
}

#[cfg(not(target_os = "linux"))]
fn unsupported() -> std::io::Result<()> {
    Err(std::io::Error::other("no widget sandbox on this system"))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    const OWN: u32 = 4242;

    /// What the filters answer to a call, without making it.
    fn verdict(call: i64, args: [u64; 6]) -> u32 {
        let arch = match std::env::consts::ARCH {
            "x86_64" => 0xc000_003e_u32,
            "aarch64" => 0xc000_00b7,
            other => panic!("no number for {other}"),
        };
        let mut data = [call as u32, arch, 0, 0].map(u32::to_le_bytes).concat();
        data.extend(args.map(u64::to_le_bytes).as_flattened());
        let answers = gpu_filters(OWN).unwrap().into_iter().map(|filter| {
            let (mut at, mut value) = (0, 0);
            loop {
                let step = &filter[at];
                at += 1;
                let jump = match u32::from(step.code) {
                    // Load a word, mask it, return, jump always or on a comparison.
                    0x20 => {
                        let word = &data[step.k as usize..][..4];
                        value = u32::from_le_bytes(word.try_into().unwrap());
                        continue;
                    }
                    0x54 => {
                        value &= step.k;
                        continue;
                    }
                    0x06 => return step.k,
                    0x05 => {
                        at += step.k as usize;
                        continue;
                    }
                    0x15 => value == step.k,
                    0x25 => value > step.k,
                    0x35 => value >= step.k,
                    code => panic!("unknown instruction {code:#x}"),
                };
                at += usize::from(if jump { step.jt } else { step.jf });
            }
        });
        // As the kernel ranks them: the lowest signed action wins.
        answers.min_by_key(|answer| *answer as i32).unwrap()
    }

    #[test]
    fn the_gpu_process_may_control_only_itself() {
        let kill = libc::SECCOMP_RET_KILL_PROCESS;
        let allow = libc::SECCOMP_RET_ALLOW;
        let own = u64::from(OWN);
        for (name, call, first, second, answer) in [
            ("read", libc::SYS_read, 0, 0, allow),
            ("device call", libc::SYS_ioctl, 5, 0, allow),
            ("kill", libc::SYS_kill, own, 0, kill),
            ("tkill", libc::SYS_tkill, own, 0, kill),
            ("sigqueue", libc::SYS_rt_sigqueueinfo, own, 0, kill),
            ("tgsigqueue", libc::SYS_rt_tgsigqueueinfo, own, own, kill),
            ("pidfd signal", libc::SYS_pidfd_send_signal, 3, 0, kill),
            ("own abort", libc::SYS_tgkill, own, own + 1, allow),
            ("another's thread", libc::SYS_tgkill, own + 1, own, kill),
            ("own limits", libc::SYS_prlimit64, 0, 0, allow),
            ("own limits by number", libc::SYS_prlimit64, own, 0, allow),
            ("another's limits", libc::SYS_prlimit64, own + 1, 0, kill),
            ("flags", libc::SYS_fcntl, 0, libc::F_GETFL as u64, allow),
            ("owner", libc::SYS_fcntl, 0, libc::F_SETOWN as u64, kill),
            ("owner ex", libc::SYS_fcntl, 0, F_SETOWN_EX, kill),
            (
                "thread",
                libc::SYS_clone,
                libc::CLONE_THREAD as u64,
                0,
                allow,
            ),
            ("process", libc::SYS_clone, 0, 0, kill),
            ("socket", libc::SYS_socket, 0, 0, kill),
            #[cfg(target_arch = "x86_64")]
            ("x32", libc::SYS_read | 0x4000_0000, 0, 0, kill),
        ] {
            assert_eq!(verdict(call, [first, second, 0, 0, 0, 0]), answer, "{name}");
        }
        let missing = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
        assert_eq!(verdict(libc::SYS_clone3, [0; 6]), missing);
        let refused = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
        for (name, call) in [
            ("shared memory", libc::SYS_shmget),
            ("attach by number", libc::SYS_shmat),
            ("message queue", libc::SYS_msgget),
            ("send by number", libc::SYS_msgsnd),
            ("semaphore", libc::SYS_semget),
            ("semaphore by number", libc::SYS_semop),
            ("named queue", libc::SYS_mq_open),
            ("advice on another's memory", libc::SYS_process_madvise),
            ("mode", libc::SYS_fchmodat),
            ("mode with flags", SYS_FCHMODAT2),
            ("owner", libc::SYS_fchownat),
            ("times", libc::SYS_utimensat),
            ("extended attribute", libc::SYS_setxattr),
            ("extended attribute at", SYS_SETXATTRAT),
            ("file flags", SYS_FILE_SETATTR),
        ] {
            assert_eq!(verdict(call, [0; 6]), refused, "{name}");
        }
    }
}
