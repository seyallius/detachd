//! Process identity and process-group signalling on Linux.
//!
//! A PID is reused, so it never names a process on its own. Anything that signals
//! a recorded process first checks its start time (`/proc/<pid>/stat`), the boot id
//! and the execution marker in its environment (`/proc/<pid>/environ`, fixed at
//! exec). The `unsafe` calls are `waitid` (a wait that does not reap) and `kill`; each
//! is commented where it is made.

use std::{fs, io};

/// What makes a recorded process recognisable later: its PID, start time in clock
/// ticks since boot, and the boot it ran in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub pid: u32,
    pub start_ticks: i64,
    pub boot_id: String,
}

/// The current boot's id. A start time means nothing across a reboot.
pub fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

/// The fields after the command name in a `/proc/<pid>/stat` line. The name is in
/// parentheses and may hold spaces or parentheses, so counting starts after the
/// last `)`. The first field after it is field 3, the state.
fn fields_after_name(stat: &str) -> Option<std::str::SplitWhitespace<'_>> {
    Some(stat.rsplit_once(')')?.1.split_whitespace())
}

/// Field 22, `starttime`, of a `/proc/<pid>/stat` line.
pub fn start_ticks_of(stat: &str) -> Option<i64> {
    fields_after_name(stat)?.nth(19)?.parse().ok()
}

/// Field 5, the process group id, of a `/proc/<pid>/stat` line.
pub fn group_of(stat: &str) -> Option<u32> {
    fields_after_name(stat)?.nth(2)?.parse().ok()
}

/// The identity of a live process now.
pub fn identity(pid: u32) -> io::Result<Identity> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let start_ticks = start_ticks_of(&stat)
        .ok_or_else(|| io::Error::other("the process stat line is not readable"))?;
    Ok(Identity {
        pid,
        start_ticks,
        boot_id: boot_id()?,
    })
}

/// Whether the process carries `name=value` in the environment it started with.
pub fn has_marker(pid: u32, name: &str, value: &str) -> io::Result<bool> {
    let environ = fs::read(format!("/proc/{pid}/environ"))?;
    let wanted = format!("{name}={value}");
    Ok(environ
        .split(|byte| *byte == 0)
        .any(|entry| entry == wanted.as_bytes()))
}

/// Whether `recorded` still names the process it was recorded for, and that process
/// carries the marker. A process that cannot be read is treated as not matching.
pub fn is_recorded(recorded: &Identity, name: &str, value: &str) -> bool {
    let Ok(now) = identity(recorded.pid) else {
        return false;
    };
    now == *recorded && has_marker(recorded.pid, name, value).unwrap_or(false)
}

/// Every PID whose environment carries the marker. Used at startup to find a run
/// whose identity was never recorded.
pub fn pids_with_marker(name: &str, value: &str) -> io::Result<Vec<u32>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|text| text.parse::<u32>().ok())
        else {
            continue;
        };
        if has_marker(pid, name, value).unwrap_or(false) {
            found.push(pid);
        }
    }
    Ok(found)
}

/// Blocks until the child `pid` has exited, without reaping it. While it stays
/// unreaped its PID and process group id cannot be reused, so the caller can still
/// signal its group safely. Only the caller may reap it afterwards.
#[allow(unsafe_code)] // `waitid` with WNOWAIT; see the SAFETY comments inside.
pub fn wait_until_exited(pid: u32) -> io::Result<()> {
    let id = pid as libc::id_t;
    loop {
        // SAFETY: `siginfo_t` is plain data for which all-zero bytes are a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `waitid` writes only into `info`. WNOWAIT leaves the child waitable,
        // so the child is not reaped and its PID stays reserved.
        let result = unsafe {
            libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT)
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Sends `signal` to every process in the group `pgid`. A group that no longer
/// exists is not an error, since it has nothing left to stop.
pub fn signal_group(pgid: u32, signal: libc::c_int) -> io::Result<()> {
    let pid = i32::try_from(pgid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| io::Error::other("the process group id must be positive"))?;
    send(-pid, signal)
}

/// Sends `signal` to one process. A process that no longer exists is not an error.
pub fn signal_pid(pid: u32, signal: libc::c_int) -> io::Result<()> {
    let pid = i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| io::Error::other("the process id must be positive"))?;
    send(pid, signal)
}

/// Sends `signal` to a positive pid, or to the group whose id is the absolute value
/// of a negative target. Zero is never passed, since it would address the caller's
/// own group.
#[allow(unsafe_code)] // The one `kill` call in the crate; see the SAFETY comment inside.
fn send(target: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: `kill` reads two integers and touches no memory. The target is never
    // zero, so it cannot address the caller's own group.
    let result = unsafe { libc::kill(target, signal) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

/// Signals every process that carries the marker, one by one. Descendants that left
/// their group (for example with `setsid`) are found this way, since they still
/// carry the environment they started with. A marker is unique to one run, so a
/// reused PID does not match. The check runs just before each signal; the gap
/// between them is a small residual race that is accepted and documented.
pub fn signal_marked(name: &str, value: &str, signal: libc::c_int) -> io::Result<usize> {
    let mut signalled = 0;
    for pid in pids_with_marker(name, value)? {
        if has_marker(pid, name, value).unwrap_or(false) {
            signal_pid(pid, signal)?;
            signalled += 1;
        }
    }
    Ok(signalled)
}

/// Kills the group led by `recorded`, but only while that process is still the
/// recorded one. Returns whether a signal was sent.
pub fn kill_recorded_group(
    recorded: &Identity,
    name: &str,
    value: &str,
    signal: libc::c_int,
) -> io::Result<bool> {
    if !is_recorded(recorded, name, value) {
        return Ok(false);
    }
    signal_group(recorded.pid, signal)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::{os::unix::process::CommandExt, process::Command};

    use super::*;

    const NAME: &str = "DETACHD_TEST_MARKER";

    #[test]
    fn fields_are_counted_after_a_command_name_that_contains_parentheses() {
        let stat = "123 (my (weird) name) S 1 123 123 0 -1 4194560 100 0 0 0 0 0 0 0 20 0 1 0 987654 0 0";
        assert_eq!(start_ticks_of(stat), Some(987_654));
        assert_eq!(group_of(stat), Some(123));
        assert_eq!(start_ticks_of("truncated (x) S"), None);
        assert_eq!(start_ticks_of("no name here"), None);
    }

    #[test]
    fn an_exited_child_stays_waitable_after_it_is_observed() {
        let mut child = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        wait_until_exited(child.id()).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(3));
    }

    #[test]
    fn a_group_that_does_not_exist_is_not_an_error_and_an_invalid_one_is() {
        assert!(signal_group(2_147_483_600, libc::SIGTERM).is_ok());
        assert!(signal_group(0, libc::SIGTERM).is_err());
        assert!(signal_group(u32::MAX, libc::SIGTERM).is_err());
    }

    #[test]
    fn a_recorded_process_is_recognised_only_with_its_marker_and_is_gone_after_reaping() {
        let mut child = Command::new("sleep")
            .arg("30")
            .env(NAME, "run-1")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let recorded = identity(pid).unwrap();
        assert!(is_recorded(&recorded, NAME, "run-1"));
        assert!(!is_recorded(&recorded, NAME, "run-2"));
        assert!(pids_with_marker(NAME, "run-1").unwrap().contains(&pid));

        // A different start time is a different process, even with the same PID.
        let reused = Identity {
            start_ticks: recorded.start_ticks + 1,
            ..recorded.clone()
        };
        assert!(!is_recorded(&reused, NAME, "run-1"));
        assert!(!kill_recorded_group(&reused, NAME, "run-1", libc::SIGKILL).unwrap());

        assert!(kill_recorded_group(&recorded, NAME, "run-1", libc::SIGKILL).unwrap());
        child.wait().unwrap();
        assert!(!is_recorded(&recorded, NAME, "run-1"));
    }
}
