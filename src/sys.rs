//! the only unsafe code: system calls the standard library doesn't offer
#![allow(unsafe_code)]
use crate::state::{Fail, Res};
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};
use std::time::{Duration, Instant};

static STOPPED: AtomicBool = AtomicBool::new(false);
/// the first stop signal and who sent it, -1 for the kernel itself
static SENDER: [AtomicI32; 2] = [AtomicI32::new(0), AtomicI32::new(0)];
static PIPE: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];
const STOP_SIGNALS: [i32; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

/// notes the signal and wakes whoever sits in `wait`. nothing else is safe to do in here
extern "C" fn on_signal(n: i32, info: *const libc::siginfo_t, _: *const libc::c_void) {
    if STOP_SIGNALS.contains(&n) && !STOPPED.swap(true, SeqCst) {
        let pid = unsafe { if (*info).si_code <= 0 { (*info).si_pid() } else { -1 } };
        SENDER[1].store(pid, SeqCst);
        SENDER[0].store(n, SeqCst);
    }
    unsafe {
        let errno = *libc::__errno_location();
        libc::write(PIPE[1].load(SeqCst), [0u8].as_ptr().cast(), 1);
        *libc::__errno_location() = errno;
    }
}

fn handle(signals: &[i32], handler: libc::sighandler_t) {
    for &n in signals {
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = handler;
            // without SA_RESTART, so a signal also ends a wait for the lock
            act.sa_flags = if handler == libc::SIG_IGN { 0 } else { libc::SA_SIGINFO };
            libc::sigaction(n, &act, std::ptr::null_mut());
        }
    }
}

/// call first. an ended child and the lock's alarm wake us, a stop signal still ends the process
pub fn start() {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == 0 {
        PIPE[0].store(fds[0], SeqCst);
        PIPE[1].store(fds[1], SeqCst);
    }
    handle(&[libc::SIGCHLD, libc::SIGALRM], on_signal as *const () as usize);
}

/// from now on a stop signal is only noted
pub fn catch_stops() {
    handle(&STOP_SIGNALS, on_signal as *const () as usize);
}

/// while cleaning up, nothing may interrupt us any more
pub fn ignore_stops() {
    handle(&STOP_SIGNALS, libc::SIG_IGN);
    STOPPED.store(false, SeqCst);
}

pub fn stopped() -> bool {
    STOPPED.load(SeqCst)
}

/// a program with its parents, by name and pid only, as arguments can hold secrets
pub fn lineage(pid: u32) -> Option<String> {
    let (mut found, mut next) = (vec![], pid);
    while found.len() < 4 && next > 1 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{next}/stat")) else { break };
        let (Some(from), Some(to)) = (stat.find('('), stat.rfind(')')) else { break };
        found.push(format!("{} (pid {next})", &stat[from + 1..to]));
        next = stat[to + 1..].split_whitespace().nth(1).and_then(|p| p.parse().ok()).unwrap_or(0);
    }
    (!found.is_empty()).then(|| found.join(", started by "))
}

/// who sent the stop signal. ask at once, a short-lived sender is soon gone
pub fn stopped_by() -> Option<String> {
    let name = match SENDER[0].load(SeqCst) {
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        libc::SIGHUP => "SIGHUP",
        _ => return None,
    };
    Some(match SENDER[1].load(SeqCst) {
        -1 => format!("{name} from its terminal, by Ctrl-C or because it closed"),
        0 => format!("{name} from outside its container"),
        pid => format!("{name} from {}", lineage(pid as u32).unwrap_or_else(|| format!("pid {pid}, which is gone already"))),
    })
}

/// sleeps until one of the files can be read, any signal arrives or the time is up. says which files are ready
pub fn wait<const N: usize>(files: [&File; N], time: Duration) -> [bool; N] {
    let mut fds: Vec<libc::pollfd> = files
        .iter()
        .map(|f| f.as_raw_fd())
        .chain([PIPE[0].load(SeqCst)])
        .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
        .collect();
    let ms = time.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) } > 0;
    if ready && fds[N].revents != 0 {
        let mut old = [0u8; 64];
        while unsafe { libc::read(fds[N].fd, old.as_mut_ptr().cast(), old.len()) } == old.len() as isize {}
    }
    std::array::from_fn(|i| ready && fds[i].revents != 0)
}

pub fn nap(seconds: f64) {
    wait([], Duration::from_secs_f64(seconds));
}

/// the kernel hands the lock out in turn, so nobody spins on it
pub fn lock(f: &File, seconds: f64) -> Res<()> {
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    // the alarm repeats, because one that comes just before the call would be missed
    let alarm = |us| unsafe {
        let every = libc::timeval { tv_sec: 0, tv_usec: us };
        libc::setitimer(libc::ITIMER_REAL, &libc::itimerval { it_interval: every, it_value: every }, std::ptr::null_mut());
    };
    alarm(100_000);
    let done = loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            break Err(e.into());
        } else if stopped() {
            break Err(Fail::Cancelled);
        } else if Instant::now() > end {
            break Err(Fail::LockBusy);
        }
    };
    alarm(0);
    done
}

pub fn make_fifo(path: &Path) -> io::Result<()> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// becomes readable when something in the folder changes. a user has few of these, so there may be none left
pub fn watch(folder: &Path) -> Option<File> {
    let name = CString::new(folder.as_os_str().as_bytes()).ok()?;
    unsafe {
        let fd = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
        if fd < 0 {
            return None;
        }
        let f = File::from_raw_fd(fd);
        (libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_MODIFY | libc::IN_MOVED_TO) >= 0).then_some(f)
    }
}

/// in a session of its own, so Ctrl-C in our terminal doesn't reach it
pub fn new_session(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

/// if the machine runs out, a restartable build should go before someone's agent, and before the runner that notes how it ended.
/// that one inherits the score of whoever asked for the job, which can be high already
pub fn goes_first(cmd: &mut Command) {
    let path = "/proc/self/oom_score_adj";
    let _ = std::fs::write(path, "0"); // refused if root raised it, and then we stay where we are
    let ours = std::fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let score = format!("{}", i32::min(ours + 300, 1000));
    unsafe {
        cmd.pre_exec(move || {
            let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY);
            libc::write(fd, score.as_ptr().cast(), score.len());
            libc::close(fd);
            Ok(())
        });
    }
}

/// memory the last look needed. a waiting client may sleep for hours
pub fn give_back() {
    #[cfg(target_env = "gnu")] // others have no such call
    unsafe {
        libc::malloc_trim(0)
    };
}

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn cpus() -> f64 {
    unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as f64
}

pub fn ticks_per_second() -> f64 {
    unsafe { libc::sysconf(libc::_SC_CLK_TCK) as f64 }
}

/// (total, free) bytes
pub fn disk(path: &Path) -> (u64, u64) {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else { return (0, 0) };
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(name.as_ptr(), &mut s) != 0 {
            return (0, 0);
        }
        (s.f_blocks * s.f_frsize, s.f_bavail * s.f_frsize)
    }
}

/// hours and minutes, local time, as 01:05
pub fn clock() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut t: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut t);
        format!("{:02}:{:02}", t.tm_hour, t.tm_min)
    }
}

/// whether the disk can share blocks between two copies of a file
pub fn clone_file(from: &File, to: &File) -> bool {
    unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) == 0 }
}
