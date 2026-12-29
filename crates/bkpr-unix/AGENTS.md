# bkpr-unix

Typed Unix process and descriptor contracts shared by the backend, the command-line programs and the clients. It also builds for Android. No product policy, async runtime or Bkpr types. Prefer std and `rustix`; add something here only when several callers need the same ownership rule.

`ProcessGroup` owns a std `Child` that leads its own group. The unreaped leader is what keeps the PID and PGID from being reused, so every group signal must happen before the reap. `exited()` observes with `WNOWAIT`; only `wait()` and `terminate()` reap. After that no signal is sent, even if a helper is still running: nothing then proves that the group is ours. Don't expose the inner `Child`: its `try_wait()` reaps. `abandon()` consumes the group and is only for an owner that can't block on a stuck leader.

`poll`, `poll_one`, `poll_until` and `readable` are the only way to wait for descriptors in the first-party crates. They take borrowed descriptors, so pass the owner or a `BorrowedFd` from it, never a stored number; leave out an absent descriptor instead of passing `-1`. Use an array for a fixed set and `PollSet` for one that varies, so that a wait doesn't allocate. `poll`, `poll_one` and `readable` report a signal handler as `Interrupted`, because callers often have something to check before they wait again. `poll_until` starts over. `tests/interrupted_poll.rs` has no harness, so that the signal reaches the waiting thread.

macOS returns `EPERM` for a group whose only member is a zombie. `signal()` treats that as an empty group only once the leader has exited.

`process-wrap` 11.1.0 was evaluated for this (see `crates/bkpr/AGENTS.md`): it reaps the leader before its group wait.

Run `cargo test -p bkpr-unix -j 6` and strict Clippy.
