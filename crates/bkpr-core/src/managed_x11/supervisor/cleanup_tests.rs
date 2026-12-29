use super::*;
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;

const FIXTURE: &str = "managed_x11::supervisor::cleanup_tests::adoption_fixture";
const DEADLINE: Duration = Duration::from_secs(5);

fn pidfd(pid: u32) -> OwnedFd {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap()
}

fn exited(fd: &OwnedFd, timeout: Duration) -> bool {
    bkpr_unix::readable(fd, timeout).unwrap()
}

#[test]
#[ignore = "subreaper fixture, run only by forced_cleanup_reaps_adopted_children"]
fn adoption_fixture() -> Result<()> {
    let processes = Processes::new()?;
    let mut parent = processes.spawn(
        Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "exec 3<&0; (read -r _ <&3) & echo \"$!\"; read -r _"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    )?;
    let mut line = String::new();
    BufReader::new(parent.stdout.take().unwrap()).read_line(&mut line)?;
    let child: u32 = line.trim().parse()?;
    let parent_exit = pidfd(parent.id());
    let child_exit = pidfd(child);
    let mut pass = 0;
    processes.kill_remaining(|| {
        pass += 1;
        if pass == 2 {
            // Exercise a procfs scan that missed the newly adopted living child.
            return Ok(());
        }
        signal_children(Signal::KILL)?;
        if pass == 1 {
            // Make adoption occur after the first signal pass but before its reap.
            assert!(exited(&parent_exit, DEADLINE));
            assert!(!exited(&child_exit, Duration::ZERO));
            assert_eq!(
                crate::harness_process::parent_pid(child as i32)?,
                Some(std::process::id() as i32)
            );
            processes.stop_signal()?;
        }
        Ok(())
    })?;
    assert!(
        exited(&child_exit, Duration::ZERO),
        "adopted child survived"
    );
    assert!(matches!(reap()?, Wait::None), "owned wait state remained");

    for (script, code, signal) in [("exit 7", Some(7), None), ("kill -9 $$", None, Some(9))] {
        let child = processes.spawn(Command::new("/bin/sh").args(["-c", script]))?;
        assert!(exited(&pidfd(child.id()), DEADLINE));
        let Wait::Exited(pid, status) = reap()? else {
            panic!("the exit of {script:?} was not reported");
        };
        assert_eq!(pid, child.id());
        assert_eq!((status.code(), status.signal()), (code, signal));
    }
    Ok(())
}

#[test]
fn forced_cleanup_reaps_adopted_children() -> Result<()> {
    let mut fixture = Command::new(std::env::current_exe()?)
        .env_clear()
        .args(["--ignored", "--exact", FIXTURE, "--test-threads=1"])
        .spawn()?;
    let mut unrelated = Command::new("/bin/sh")
        .env_clear()
        .args(["-c", "read -r _; exit 37"])
        .stdin(Stdio::piped())
        .spawn()?;
    let finished = exited(&pidfd(fixture.id()), DEADLINE);
    if !finished {
        // Closing the fixture's stdin writer also releases either blocked shell.
        fixture.kill()?;
    }
    let fixture_status = fixture.wait()?;
    let unrelated_running = unrelated.try_wait()?.is_none();
    drop(unrelated.stdin.take());
    assert_eq!(unrelated.wait()?.code(), Some(37));
    assert!(unrelated_running, "unrelated process was not left alone");
    assert!(
        finished && fixture_status.success(),
        "subreaper fixture failed: {fixture_status}"
    );
    Ok(())
}
