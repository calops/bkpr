# bkpr-unix

Typed Unix process contracts shared by `bkpr` and `bkpr-core`. No product policy, async runtime or Bkpr types. Prefer std and `rustix`; add something here only when several callers need the same ownership rule.

`ProcessGroup` owns a std `Child` that leads its own group. The unreaped leader is what keeps the PID and PGID from being reused, so every group signal must happen before the reap. `exited()` observes with `WNOWAIT`; only `wait()` and `terminate()` reap. After that no signal is sent, even if a helper is still running: nothing then proves that the group is ours. Don't expose the inner `Child`: its `try_wait()` reaps. `abandon()` consumes the group and is only for an owner that can't block on a stuck leader.

macOS returns `EPERM` for a group whose only member is a zombie. `signal()` treats that as an empty group only once the leader has exited.

`process-wrap` 11.1.0 was evaluated for this (see `crates/bkpr/AGENTS.md`): it reaps the leader before its group wait.

Run `cargo test -p bkpr-unix -j 6` and strict Clippy.
