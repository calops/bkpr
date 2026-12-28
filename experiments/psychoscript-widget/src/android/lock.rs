//! Process-wide seccomp for the isolated service. ART needs its existing Binder, memory,
//! and GC facilities after the lock, so unlike the Linux CLI this filter denies specified
//! operations rather than allowing only a small set.
use crate::sandbox::{
    F_SETOWN_EX, SYS_FCHMODAT2, SYS_FILE_SETATTR, SYS_REMOVEXATTRAT, SYS_SETXATTRAT,
};
use libc::*;
use seccompiler::{
    BpfProgram, SeccompAction,
    SeccompCmpArgLen::{Dword, Qword},
    SeccompCmpOp::{Eq, MaskedEq, Ne},
    SeccompCondition, SeccompFilter, SeccompRule, apply_filter_all_threads,
};

#[cfg(target_arch = "x86_64")]
use libc::SYS_truncate as SYS_TRUNCATE;

// AArch64's Android libc bindings omit truncate (asm-generic/unistd.h).
#[cfg(target_arch = "aarch64")]
const SYS_TRUNCATE: libc::c_long = 45;

pub(super) fn enter() -> Result<(), seccompiler::Error> {
    let mut denied = [
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        #[cfg(target_arch = "x86_64")]
        SYS_creat,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        #[cfg(target_arch = "x86_64")]
        SYS_rename,
        #[cfg(target_arch = "x86_64")]
        SYS_unlink,
        #[cfg(target_arch = "x86_64")]
        SYS_mkdir,
        #[cfg(target_arch = "x86_64")]
        SYS_rmdir,
        #[cfg(target_arch = "x86_64")]
        SYS_link,
        #[cfg(target_arch = "x86_64")]
        SYS_symlink,
        #[cfg(target_arch = "x86_64")]
        SYS_mknod,
        #[cfg(target_arch = "x86_64")]
        SYS_chmod,
        #[cfg(target_arch = "x86_64")]
        SYS_chown,
        #[cfg(target_arch = "x86_64")]
        SYS_lchown,
        #[cfg(target_arch = "x86_64")]
        SYS_utime,
        #[cfg(target_arch = "x86_64")]
        SYS_utimes,
        #[cfg(target_arch = "x86_64")]
        SYS_futimesat,
        SYS_openat,
        SYS_openat2,
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_sendmsg,
        SYS_sendmmsg,
        SYS_recvmsg,
        SYS_recvmmsg,
        SYS_io_uring_setup,
        SYS_pidfd_open,
        SYS_pidfd_getfd,
        SYS_execve,
        SYS_execveat,
        SYS_ptrace,
        SYS_kill,
        SYS_tkill,
        SYS_rt_sigqueueinfo,
        SYS_rt_tgsigqueueinfo,
        SYS_pidfd_send_signal,
        SYS_process_vm_readv,
        SYS_process_vm_writev,
        SYS_process_madvise,
        SYS_process_mrelease,
        SYS_renameat,
        SYS_renameat2,
        SYS_unlinkat,
        SYS_mkdirat,
        SYS_linkat,
        SYS_symlinkat,
        SYS_mknodat,
        SYS_TRUNCATE,
        SYS_open_by_handle_at,
        SYS_fchmod,
        SYS_fchmodat,
        SYS_FCHMODAT2,
        SYS_fchown,
        SYS_fchownat,
        SYS_utimensat,
        SYS_setxattr,
        SYS_lsetxattr,
        SYS_fsetxattr,
        SYS_SETXATTRAT,
        SYS_removexattr,
        SYS_lremovexattr,
        SYS_fremovexattr,
        SYS_REMOVEXATTRAT,
        SYS_FILE_SETATTR,
        SYS_shmget,
        SYS_shmat,
        SYS_shmdt,
        SYS_shmctl,
        SYS_msgget,
        SYS_msgsnd,
        SYS_msgrcv,
        SYS_msgctl,
        SYS_semget,
        SYS_semop,
        SYS_semtimedop,
        SYS_semctl,
        SYS_mq_open,
        SYS_mq_unlink,
        SYS_bpf,
        SYS_perf_event_open,
        SYS_unshare,
        SYS_setns,
        SYS_mount,
        SYS_keyctl,
        SYS_add_key,
        SYS_request_key,
    ]
    .map(|call| (call, Vec::new()))
    .into_iter()
    .collect::<std::collections::BTreeMap<_, _>>();

    let own = u64::from(std::process::id());
    let thread = CLONE_THREAD as u64;
    denied.insert(
        SYS_clone,
        vec![SeccompRule::new(vec![SeccompCondition::new(
            0,
            Dword,
            MaskedEq(thread),
            0,
        )?])?],
    );
    denied.insert(
        SYS_sendto,
        vec![SeccompRule::new(vec![SeccompCondition::new(
            4, Qword, Ne, 0,
        )?])?],
    );
    denied.insert(
        SYS_tgkill,
        vec![SeccompRule::new(vec![SeccompCondition::new(
            0, Dword, Ne, own,
        )?])?],
    );
    denied.insert(
        SYS_prlimit64,
        vec![SeccompRule::new(vec![
            SeccompCondition::new(0, Dword, Ne, 0)?,
            SeccompCondition::new(0, Dword, Ne, own)?,
        ])?],
    );
    denied.insert(
        SYS_fcntl,
        [F_SETOWN as u64, F_SETOWN_EX]
            .into_iter()
            .map(|op| SeccompRule::new(vec![SeccompCondition::new(1, Dword, Eq, op)?]))
            .collect::<Result<_, _>>()?,
    );

    let arch = std::env::consts::ARCH.try_into()?;
    let filter = |rules, errno| -> Result<BpfProgram, seccompiler::Error> {
        Ok(SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(errno),
            arch,
        )?
        .try_into()?)
    };
    // libc falls back to clone when clone3 is missing; only clone exposes its flags to BPF.
    let clone3 = filter([(SYS_clone3, Vec::new())].into(), ENOSYS as u32)?;
    let denied = filter(denied, EACCES as u32)?;
    #[cfg(target_arch = "x86_64")]
    apply_filter_all_threads(&crate::sandbox::no_x32())?;
    apply_filter_all_threads(&clone3)?;
    apply_filter_all_threads(&denied)
}
