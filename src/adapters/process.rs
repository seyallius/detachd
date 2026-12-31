//! Process identity and process-group signalling on Linux.
//!
//! A PID is reused, so it never names a process on its own. Anything that signals
//! a recorded process first checks its start time (`/proc/<pid>/stat`), the boot id
//! and the execution marker in its environment (`/proc/<pid>/environ`, fixed at
//! exec). The `unsafe` calls are `waitid` (a wait that does not reap), `kill`,
//! `prctl` (the subreaper) and `waitpid` (one named orphan); each is commented where
//! it is made.

use std::{
    collections::BTreeSet,
    fs, io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    thread,
    time::{Duration, Instant},
};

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
        let result =
            unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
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

/// How long [`signal_marked`] keeps sweeping before it reports that processes may still
/// be running. Long enough for a loaded machine to finish an exit, short enough that a
/// session is not held for minutes.
const MARKED_DEADLINE: Duration = Duration::from_secs(5);

/// Passes that must find nothing before [`signal_marked`] stops. One empty pass can
/// miss a process whose environment is being replaced by an exec.
const QUIET_PASSES: usize = 2;

/// Time between passes in [`signal_marked`].
const MARKED_PAUSE: Duration = Duration::from_millis(20);

/// `pidfd_send_signal` and `pidfd_open` system call numbers. These are the same on
/// x86_64 and aarch64, which share the generic table; other architectures must be
/// checked before they are supported.
const SYS_PIDFD_SEND_SIGNAL: libc::c_long = 424;
const SYS_PIDFD_OPEN: libc::c_long = 434;

/// Signals every process that carries the marker, sweeping until none is found for
/// two passes in a row, or until [`MARKED_DEADLINE`] passes. Each process is named by a
/// pidfd, which refers to that process for as long as the descriptor is open. The
/// descriptor is opened before the marker is checked, and the signal is sent through
/// it, so a PID reused in between cannot receive the signal. A failure on one process
/// does not stop the others. A failure that is still there when the sweep finds
/// nothing is not an error, since nothing is left to stop. If processes keep appearing,
/// or a failure stays, the error is returned, and the caller must not treat the run as
/// contained. Blocks while it sweeps, so call it from the blocking pool.
pub fn signal_marked(name: &str, value: &str, signal: libc::c_int) -> io::Result<usize> {
    signal_marked_within(name, value, signal, MARKED_DEADLINE)
}

/// [`signal_marked`] with its deadline given, so that a test can run it briefly.
pub fn signal_marked_within(
    name: &str,
    value: &str,
    signal: libc::c_int,
    deadline: Duration,
) -> io::Result<usize> {
    let started = Instant::now();
    let mut signalled = 0;
    let mut quiet = 0;
    let mut first_error: Option<io::Error> = None;
    loop {
        let found = pids_with_marker(name, value)?;
        if found.is_empty() {
            quiet += 1;
            if quiet == QUIET_PASSES {
                if let Some(error) = &first_error {
                    tracing::warn!(%error, "a marked process failed to be signalled, but none remain");
                }
                return Ok(signalled);
            }
        } else {
            quiet = 0;
            for pid in found {
                let outcome = open_pidfd(pid).and_then(|pidfd| {
                    let Some(pidfd) = pidfd else {
                        // The process has already ended, so there is nothing to signal.
                        return Ok(false);
                    };
                    if !has_marker(pid, name, value).unwrap_or(false) {
                        return Ok(false);
                    }
                    signal_pidfd(&pidfd, signal)?;
                    Ok(true)
                });
                match outcome {
                    Ok(true) => signalled += 1,
                    Ok(false) => {}
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
        if started.elapsed() >= deadline {
            return Err(first_error.unwrap_or_else(|| {
                io::Error::other("marked processes kept appearing, so some may still be running")
            }));
        }
        thread::sleep(MARKED_PAUSE);
    }
}

/// Signals the process recorded as `recorded`, but only while the process at its PID
/// is still that one and carries the marker. The check runs through a pidfd, so the
/// signal cannot reach a process that later takes the PID. Returns whether it was
/// sent. A group is not signalled by PID here: the leader may already be reaped, and
/// its group id could then belong to something else.
pub fn signal_recorded(
    recorded: &Identity,
    name: &str,
    value: &str,
    signal: libc::c_int,
) -> io::Result<bool> {
    let Some(pidfd) = open_pidfd(recorded.pid)? else {
        return Ok(false);
    };
    if !is_recorded(recorded, name, value) {
        return Ok(false);
    }
    signal_pidfd(&pidfd, signal)?;
    Ok(true)
}

/// Opens a pidfd for `pid`. `None` means the process has already ended.
#[allow(unsafe_code)] // pidfd_open through syscall(2); see the SAFETY comment inside.
fn open_pidfd(pid: u32) -> io::Result<Option<OwnedFd>> {
    let target = libc::pid_t::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| io::Error::other("the process id must be positive"))?;
    // SAFETY: pidfd_open reads its two integer arguments and returns a new descriptor
    // or an error. Nothing else is touched.
    let result = unsafe {
        libc::syscall(
            SYS_PIDFD_OPEN,
            libc::c_long::from(target),
            libc::c_long::from(0),
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let fd = libc::c_int::try_from(result)
        .map_err(|_| io::Error::other("pidfd_open returned an invalid descriptor"))?;
    // SAFETY: the descriptor was just returned by the kernel, and nothing else owns it.
    // The OwnedFd closes it on drop.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Sends `signal` to the process a pidfd names. A process that has already ended is
/// not an error.
#[allow(unsafe_code)] // pidfd_send_signal through syscall(2); see the SAFETY comment inside.
fn signal_pidfd(pidfd: &OwnedFd, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: pidfd_send_signal reads the descriptor and the signal number. The null
    // siginfo pointer and zero flags mean it touches no memory of ours.
    let result = unsafe {
        libc::syscall(
            SYS_PIDFD_SEND_SIGNAL,
            libc::c_long::from(pidfd.as_raw_fd()),
            libc::c_long::from(signal),
            std::ptr::null::<libc::c_void>(),
            libc::c_long::from(0),
        )
    };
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

/// Makes this process a child subreaper, so that orphaned descendants are adopted
/// here instead of by init, and can be reaped by [`reap_orphans`]. Call once, before
/// any process is started.
#[allow(unsafe_code)] // prctl(PR_SET_CHILD_SUBREAPER); see the SAFETY comment inside.
pub fn become_subreaper() -> io::Result<()> {
    // SAFETY: this prctl option reads its one integer argument and changes only
    // this process's attribute. The remaining arguments are ignored by the kernel,
    // and are passed as `c_ulong`, which is what prctl's variadic form expects.
    let result = unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Reaps the zombies this process adopted as a subreaper. Only a zombie whose parent
/// is this process, whose group is not this process's own, and whose PID is not in
/// `keep` is reaped. `keep` holds the leaders that a run is still waiting for. Each
/// reap names one PID, so no other child is taken. Returns how many were reaped.
pub fn reap_orphans(keep: &BTreeSet<u32>) -> io::Result<usize> {
    let me = std::process::id();
    let own_group = group_of(&fs::read_to_string("/proc/self/stat")?);
    let mut reaped = 0;
    for entry in fs::read_dir("/proc")? {
        let Some(pid) = entry
            .ok()
            .and_then(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(mut fields) = fields_after_name(&stat) else {
            continue;
        };
        let state = fields.next();
        let parent = fields.next().and_then(|field| field.parse::<u32>().ok());
        let group = fields.next().and_then(|field| field.parse::<u32>().ok());
        let orphan =
            state == Some("Z") && parent == Some(me) && group != own_group && !keep.contains(&pid);
        if orphan && reap_one(pid)? {
            reaped += 1;
        }
    }
    Ok(reaped)
}

/// Reaps the child `pid` if it has exited. Returns whether it was reaped. A child
/// that is already gone is not an error.
#[allow(unsafe_code)] // waitpid naming one pid; see the SAFETY comment inside.
fn reap_one(pid: u32) -> io::Result<bool> {
    let Ok(target) = libc::pid_t::try_from(pid) else {
        return Ok(false);
    };
    let mut status: libc::c_int = 0;
    // SAFETY: waitpid writes only into `status`. The target is a positive pid, never
    // -1, so it cannot take a child other than the one named.
    let result = unsafe { libc::waitpid(target, &mut status, libc::WNOHANG) };
    match result {
        0 => Ok(false),
        found if found == target => Ok(true),
        _ => {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::process::CommandExt, process::Command};

    use super::*;

    const NAME: &str = "DETACHD_TEST_MARKER";

    #[test]
    fn fields_are_counted_after_a_command_name_that_contains_parentheses() {
        let stat =
            "123 (my (weird) name) S 1 123 123 0 -1 4194560 100 0 0 0 0 0 0 0 20 0 1 0 987654 0 0";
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
        assert!(!signal_recorded(&reused, NAME, "run-1", libc::SIGKILL).unwrap());

        assert!(signal_recorded(&recorded, NAME, "run-1", libc::SIGKILL).unwrap());
        child.wait().unwrap();
        assert!(!is_recorded(&recorded, NAME, "run-1"));
    }

    #[test]
    fn a_marked_process_that_cannot_be_stopped_is_reported_not_forgotten() {
        let mut child = Command::new("sleep")
            .arg("30")
            .env(NAME, "unstoppable")
            .spawn()
            .unwrap();
        // Signal 0 checks the process and kills nothing, so the process stays marked
        // throughout, and the sweep must report that rather than return success.
        let result = signal_marked_within(NAME, "unstoppable", 0, Duration::from_millis(200));
        assert!(result.is_err());
        signal_marked(NAME, "unstoppable", libc::SIGKILL).unwrap();
        child.wait().unwrap();
    }
}
