# bkpr-unix

Typed Unix process, peer and descriptor contracts shared by the backend, the command-line programs and the clients. It also builds for Android. No product policy, async runtime or Bkpr types. Prefer std and `rustix`; add something here only when several callers need the same ownership rule.

`ProcessGroup` owns a std `Child` that leads its own group. The unreaped leader is what keeps the PID and PGID from being reused, so every group signal must happen before the reap. `exited()` observes with `WNOWAIT`; only `wait()` and `terminate()` reap. After that no signal is sent, even if a helper is still running: nothing then proves that the group is ours. Don't expose the inner `Child`: its `try_wait()` reaps. `abandon()` consumes the group and is only for an owner that can't block on a stuck leader.

`poll`, `poll_one`, `poll_until` and `readable` are the only way to wait for descriptors in the first-party crates. They take borrowed descriptors, so pass the owner or a `BorrowedFd` from it, never a stored number; leave out an absent descriptor instead of passing `-1`. Use an array for a fixed set and `PollSet` for one that varies, so that a wait doesn't allocate. `poll`, `poll_one` and `readable` report a signal handler as `Interrupted`, because callers often have something to check before they wait again. `poll_until` starts over. `tests/interrupted_poll.rs` has no harness, so that the signal reaches the waiting thread.

`set_nonblocking` changes the open file, not only the descriptor. Use it on files that only this process reads or writes; for a shared socket pass `DONTWAIT` to each call instead.

`PeerCredentials` and `ExitWitness` say which process is at the other end of a Unix connection and whether it still runs. Both fail closed: another user's peer, a missing `SO_PEERPIDFD` and unsupported systems are errors, and a failed liveness check counts as an exit. On Linux, `ExitWitness::of_peer` is bound to the original peer; never replace it with `observe(pid)`, which watches whoever has the ID now. macOS has no such option, and there `PeerCredentials` is a live lookup of the last process that used the other end. Callers open the witness first, then authenticate again and refuse any difference in credentials, version or birth. Never combine separate answers: keep the one that the rest was derived from. Matching births to launches is the callers' policy.

`ChildSetup` is the only way for the first-party crates to run code between `fork` and `exec`. Its steps are a fixed enum, so that no caller can pass a closure that allocates or takes a lock. A new step may only make system calls that are async-signal-safe. `set_signal_action` can't install a handler.

`unsafe` is denied outside `child.rs`, `signal.rs` and `darwin.rs`, the macOS process queries. Those functions check sizes themselves and return raw facts; what a missing or foreign process means is the caller's policy. `nix` provides the socket options and kqueue calls that `rustix` lacks or only has as `unsafe`.

macOS returns `EPERM` for a group whose only member is a zombie. `signal()` treats that as an empty group there, once the leader has exited. On Linux `EPERM` is always reported.

`process-wrap` 11.1.0 was evaluated for this (see `crates/bkpr/AGENTS.md`): it reaps the leader before its group wait.

Run `cargo test -p bkpr-unix -j 6` and strict Clippy.
