//! Code that runs between `fork` and `exec`. The parent is multithreaded, so nothing
//! here may allocate, lock, or panic: raw syscalls on data prepared in advance only.
//!
//! ```text
//! supervisor thread -> A (host pid namespace; watches the control pipe)
//!                      `- B (pid 1: mounts, reaps)
//!                         `- C (drops privileges, execs the command)
//! ```
//!
//! Closing the control pipe makes A kill B. The kernel then kills everything else in
//! the pid namespace, `setsid` or not, and reaps it before A's `waitpid` returns.

use std::ffi::{CStr, CString};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::RawFd;
use std::ptr::null;

use libc::{c_int, c_long, c_uint, c_ulong, pid_t};

// linux/mount.h and linux/keyctl.h values the libc crate does not export for Linux.
const OPEN_TREE_CLONE: c_uint = 1;
const MOVE_MOUNT_F_EMPTY_PATH: c_uint = 0x4;
const MOVE_MOUNT_T_EMPTY_PATH: c_uint = 0x40;
const MOUNT_ATTR_RDONLY: u64 = 0x1;
const MOUNT_ATTR_NOSUID: u64 = 0x2;
const MOUNT_ATTR_NODEV: u64 = 0x4;
const KEYCTL_JOIN_SESSION_KEYRING: c_int = 1;

#[repr(C)]
struct MountAttr {
    set: u64,
    clear: u64,
    propagation: u64,
    userns_fd: u64,
}

pub struct Bind {
    pub src: CString,
    /// Relative to the sandbox root.
    pub dst: CString,
    pub read_only: bool,
}

pub struct Plan {
    pub control: RawFd,
    pub parent: pid_t,
    /// `None` runs without namespaces, on the host's filesystem.
    pub namespaces: Option<Namespaces>,
    /// Absolute path in the filesystem the command sees.
    pub workdir: CString,
    pub interactive: bool,
    pub cpus: Option<libc::cpu_set_t>,
    pub memory_bytes: Option<u64>,
}

pub struct Namespaces {
    pub root: CString,
    pub binds: Vec<Bind>,
    pub isolate_network: bool,
    pub uid_map: Vec<u8>,
    pub gid_map: Vec<u8>,
}

/// `Command::spawn` only carries an errno back, so the step travels in the high bits.
#[derive(Clone, Copy)]
enum Step {
    Supervise = 1,
    Unshare,
    MapIds,
    Loopback,
    Root,
    Bind,
    Dev,
    Proc,
    Pivot,
    Limits,
    Privileges,
    Workdir,
}

pub fn describe(error: &io::Error) -> String {
    let Some(code) = error.raw_os_error() else {
        return error.to_string();
    };
    let step = match code >> 16 {
        1 => "supervise process",
        2 => "unshare namespaces",
        3 => "map user ids",
        4 => "bring up loopback",
        5 => "mount root",
        6 => "bind mount",
        7 => "mount /dev",
        8 => "mount /proc",
        9 => "pivot root",
        10 => "apply resource limits",
        11 => "drop privileges",
        12 => "enter working directory",
        _ => return format!("exec: {error}"),
    };
    format!("{step}: {}", io::Error::from_raw_os_error(code & 0xffff))
}

fn fail(step: Step) -> io::Error {
    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    io::Error::from_raw_os_error(((step as i32) << 16) | errno)
}

fn check(result: impl Into<i64>, step: Step) -> io::Result<c_int> {
    let result = result.into();
    if result < 0 {
        Err(fail(step))
    } else {
        Ok(result as c_int)
    }
}

/// Returns only in the process that is about to exec.
///
/// # Safety
/// Must run in a freshly forked child, as a `pre_exec` hook.
pub unsafe fn enter(plan: &Plan) -> io::Result<()> {
    unsafe {
        if !plan.interactive {
            check(libc::setsid(), Step::Supervise)?;
        }
        // Terminal signals are for the command, not its supervisors.
        let mut all: libc::sigset_t = zeroed();
        libc::sigfillset(&mut all);
        libc::sigprocmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());

        match &plan.namespaces {
            Some(ns) => {
                enter_namespaces(plan, ns)?;
            }
            None => {
                check(
                    libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0),
                    Step::Supervise,
                )?;
                let child = check(libc::fork(), Step::Supervise)?;
                if child > 0 {
                    supervise(plan.control, child, true);
                }
                check(
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0),
                    Step::Supervise,
                )?;
            }
        }
        become_command(plan)
    }
}

unsafe fn enter_namespaces(plan: &Plan, ns: &Namespaces) -> io::Result<()> {
    unsafe {
        let mut flags = libc::CLONE_NEWUSER
            | libc::CLONE_NEWPID
            | libc::CLONE_NEWNS
            | libc::CLONE_NEWIPC
            | libc::CLONE_NEWUTS;
        if ns.isolate_network {
            flags |= libc::CLONE_NEWNET;
        }
        check(libc::unshare(flags), Step::Unshare)?;
        // After unshare: gaining capabilities clears the parent-death signal.
        check(
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0),
            Step::Supervise,
        )?;
        if libc::getppid() != plan.parent {
            libc::_exit(1);
        }
        write_file(c"/proc/self/setgroups", b"deny")?;
        write_file(c"/proc/self/uid_map", &ns.uid_map)?;
        write_file(c"/proc/self/gid_map", &ns.gid_map)?;
        check(libc::sethostname(c"tetrabench".as_ptr(), 10), Step::Unshare)?;
        if ns.isolate_network {
            loopback_up()?;
        }

        let own = check(
            libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0),
            Step::Supervise,
        )?;
        let init = check(libc::fork(), Step::Supervise)?;
        if init > 0 {
            supervise(plan.control, init, false);
        }
        check(
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0),
            Step::Supervise,
        )?;
        let mut parent = libc::pollfd {
            fd: own,
            events: libc::POLLIN,
            revents: 0,
        };
        if libc::poll(&mut parent, 1, 0) != 0 {
            libc::_exit(1);
        }
        mount_root(ns)?;
        // This process still holds a copy of the daemon's memory.
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);

        let command = check(libc::fork(), Step::Supervise)?;
        if command > 0 {
            libc::close_range(3, c_uint::MAX, 0);
            loop {
                let mut status = 0;
                if libc::waitpid(-1, &mut status, 0) == command {
                    libc::_exit(exit_code(status));
                }
            }
        }
        Ok(())
    }
}

unsafe fn become_command(plan: &Plan) -> io::Result<()> {
    unsafe {
        if !plan.interactive {
            check(libc::setsid(), Step::Supervise)?;
        }
        if let Some(cpus) = &plan.cpus {
            check(
                libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), cpus),
                Step::Limits,
            )?;
        }
        // Verifiers only: DATA charges anonymous virtual reservations, including
        // the large, mostly untouched address ranges JIT agents need at startup.
        if let Some(bytes) = plan.memory_bytes {
            set_limit(libc::RLIMIT_DATA, bytes)?;
        }
        set_limit(libc::RLIMIT_CORE, 0)?;

        libc::syscall(
            libc::SYS_keyctl,
            KEYCTL_JOIN_SESSION_KEYRING,
            null::<libc::c_char>(),
        );
        if plan.namespaces.is_some() {
            // Matters when the daemon is root: exec would otherwise keep the
            // capabilities needed to remount read-only binds writable.
            for capability in 0..64 as c_ulong {
                if libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0) != 0 {
                    break;
                }
            }
        }
        check(
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0),
            Step::Privileges,
        )?;
        libc::umask(0o022);
        check(libc::chdir(plan.workdir.as_ptr()), Step::Workdir)?;
        let mut none: libc::sigset_t = zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        Ok(())
    }
}

unsafe fn set_limit(resource: libc::__rlimit_resource_t, bytes: u64) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    check(unsafe { libc::setrlimit(resource, &limit) }, Step::Limits)?;
    Ok(())
}

unsafe fn mount_root(ns: &Namespaces) -> io::Result<()> {
    unsafe {
        check(
            libc::mount(
                null(),
                c"/".as_ptr(),
                null(),
                libc::MS_REC | libc::MS_PRIVATE,
                null(),
            ),
            Step::Root,
        )?;
        let root = clone_tree(&ns.root, MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV, Step::Root)?;
        check(
            libc::syscall(
                libc::SYS_move_mount,
                root,
                c"".as_ptr(),
                libc::AT_FDCWD,
                ns.root.as_ptr(),
                MOVE_MOUNT_F_EMPTY_PATH,
            ),
            Step::Root,
        )?;
        check(libc::fchdir(root), Step::Root)?;

        mount_dev(root)?;
        // Before the pivot: the kernel wants an unobstructed /proc still in view.
        check(
            libc::mount(
                c"proc".as_ptr(),
                c"proc".as_ptr(),
                c"proc".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                null(),
            ),
            Step::Proc,
        )?;
        for bind in &ns.binds {
            let mut attributes = MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV;
            if bind.read_only {
                attributes |= MOUNT_ATTR_RDONLY;
            }
            attach(root, &bind.src, &bind.dst, attributes, Step::Bind)?;
        }

        check(
            libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()),
            Step::Pivot,
        )?;
        check(libc::umount2(c".".as_ptr(), libc::MNT_DETACH), Step::Pivot)?;
        check(libc::chdir(c"/".as_ptr()), Step::Pivot)?;
        Ok(())
    }
}

unsafe fn mount_dev(root: RawFd) -> io::Result<()> {
    unsafe {
        check(
            libc::mount(
                c"tmpfs".as_ptr(),
                c"dev".as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NOEXEC,
                c"mode=755".as_ptr().cast(),
            ),
            Step::Dev,
        )?;
        for (host, inside) in [
            (c"/dev/null", c"dev/null"),
            (c"/dev/zero", c"dev/zero"),
            (c"/dev/full", c"dev/full"),
            (c"/dev/random", c"dev/random"),
            (c"/dev/urandom", c"dev/urandom"),
            (c"/dev/tty", c"dev/tty"),
        ] {
            let flags = libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC;
            let node = check(libc::open(inside.as_ptr(), flags, 0o600), Step::Dev)?;
            libc::close(node);
            attach(root, host, inside, MOUNT_ATTR_NOSUID, Step::Dev)?;
        }
        for (target, link) in [
            (c"/proc/self/fd", c"dev/fd"),
            (c"/proc/self/fd/0", c"dev/stdin"),
            (c"/proc/self/fd/1", c"dev/stdout"),
            (c"/proc/self/fd/2", c"dev/stderr"),
            (c"pts/ptmx", c"dev/ptmx"),
        ] {
            check(libc::symlink(target.as_ptr(), link.as_ptr()), Step::Dev)?;
        }
        check(libc::mkdir(c"dev/shm".as_ptr(), 0o777), Step::Dev)?;
        check(libc::chmod(c"dev/shm".as_ptr(), 0o1777), Step::Dev)?;
        check(libc::mkdir(c"dev/pts".as_ptr(), 0o755), Step::Dev)?;
        check(
            libc::mount(
                c"devpts".as_ptr(),
                c"dev/pts".as_ptr(),
                c"devpts".as_ptr(),
                libc::MS_NOSUID | libc::MS_NOEXEC,
                c"newinstance,ptmxmode=0666,mode=620".as_ptr().cast(),
            ),
            Step::Dev,
        )?;
        Ok(())
    }
}

/// Clones the mount tree at `src` with `attributes` set throughout.
unsafe fn clone_tree(src: &CStr, attributes: u64, step: Step) -> io::Result<RawFd> {
    unsafe {
        let recursive = libc::AT_RECURSIVE as c_uint;
        let tree = check(
            libc::syscall(
                libc::SYS_open_tree,
                libc::AT_FDCWD,
                src.as_ptr(),
                OPEN_TREE_CLONE | recursive | libc::O_CLOEXEC as c_uint,
            ),
            step,
        )?;
        let attr = MountAttr {
            set: attributes,
            clear: 0,
            propagation: 0,
            userns_fd: 0,
        };
        check(
            libc::syscall(
                libc::SYS_mount_setattr,
                tree,
                c"".as_ptr(),
                libc::AT_EMPTY_PATH as c_uint | recursive,
                &attr,
                size_of::<MountAttr>(),
            ),
            step,
        )?;
        Ok(tree)
    }
}

unsafe fn attach(
    root: RawFd,
    src: &CStr,
    dst: &CStr,
    attributes: u64,
    step: Step,
) -> io::Result<()> {
    unsafe {
        let tree = clone_tree(src, attributes, step)?;
        let target = open_in_root(root, dst, libc::O_PATH | libc::O_CLOEXEC);
        if target < 0 {
            return Err(fail(step));
        }
        check(
            libc::syscall(
                libc::SYS_move_mount,
                tree,
                c"".as_ptr(),
                target,
                c"".as_ptr(),
                MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
            ),
            step,
        )?;
        libc::close(target);
        libc::close(tree);
        Ok(())
    }
}

/// `openat2` that treats `root` as `/`, for symlinks and `..` alike. -1 sets errno.
pub fn open_in_root(root: RawFd, path: &CStr, flags: c_int) -> RawFd {
    unsafe {
        let mut how: libc::open_how = zeroed();
        how.flags = flags as u64;
        how.resolve = libc::RESOLVE_IN_ROOT;
        libc::syscall(
            libc::SYS_openat2,
            root,
            path.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        ) as RawFd
    }
}

unsafe fn write_file(path: &CStr, data: &[u8]) -> io::Result<()> {
    unsafe {
        let fd = check(
            libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC),
            Step::MapIds,
        )?;
        check(
            libc::write(fd, data.as_ptr().cast(), data.len()) as c_long,
            Step::MapIds,
        )?;
        libc::close(fd);
        Ok(())
    }
}

unsafe fn loopback_up() -> io::Result<()> {
    const SIOCGIFFLAGS: c_ulong = 0x8913;
    const SIOCSIFFLAGS: c_ulong = 0x8914;
    #[repr(C)]
    struct Request {
        name: [u8; 16],
        flags: i16,
        padding: [u8; 22],
    }
    let mut request = Request {
        name: *b"lo\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        flags: 0,
        padding: [0; 22],
    };
    unsafe {
        let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
        let socket = check(libc::socket(libc::AF_INET, kind, 0), Step::Loopback)?;
        check(
            libc::ioctl(socket, SIOCGIFFLAGS as _, &mut request),
            Step::Loopback,
        )?;
        request.flags |= libc::IFF_UP as i16;
        check(
            libc::ioctl(socket, SIOCSIFFLAGS as _, &request),
            Step::Loopback,
        )?;
        libc::close(socket);
    }
    Ok(())
}

fn exit_code(status: c_int) -> c_int {
    if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        libc::WEXITSTATUS(status)
    }
}

/// Waits for `child` to exit or the control pipe to close, then exits with its status.
/// With `descendants`, also kills whatever `child` left behind.
unsafe fn supervise(control: RawFd, child: pid_t, descendants: bool) -> ! {
    unsafe {
        // Drops everything inherited: other sandboxes' control pipes and our own write end.
        if control != 3 {
            libc::dup2(control, 3);
        }
        let pidfd = libc::syscall(libc::SYS_pidfd_open, child, 0) as c_int;
        if pidfd < 0 {
            libc::kill(child, libc::SIGKILL);
        } else if pidfd != 4 {
            libc::dup2(pidfd, 4);
        }
        libc::close_range(5, c_uint::MAX, 0);

        let mut fds = [3, 4].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        while pidfd >= 0 && libc::poll(fds.as_mut_ptr(), 2, -1) < 0 {}
        if fds[1].revents == 0 {
            libc::kill(child, libc::SIGKILL);
        }
        let mut status = 0;
        while libc::waitpid(child, &mut status, 0) < 0 {}
        if descendants {
            libc::kill(-child, libc::SIGKILL);
            kill_orphans();
        }
        libc::_exit(exit_code(status))
    }
}

/// As a subreaper, every surviving descendant ends up as our direct child.
unsafe fn kill_orphans() {
    unsafe {
        loop {
            let list = libc::open(c"/proc/thread-self/children".as_ptr(), libc::O_RDONLY);
            let mut buffer = [0u8; 4096];
            let read = libc::read(list, buffer.as_mut_ptr().cast(), buffer.len());
            libc::close(list);
            let mut pid: pid_t = 0;
            for byte in buffer.iter().take(read.max(0) as usize) {
                if byte.is_ascii_digit() {
                    pid = pid.wrapping_mul(10).wrapping_add((byte - b'0') as pid_t);
                } else {
                    // A pid cut off by the buffer is picked up next round.
                    if pid > 1 {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    pid = 0;
                }
            }
            let mut reaped = 1;
            while reaped > 0 {
                reaped = libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG);
            }
            if reaped < 0 {
                return;
            }
            libc::usleep(500);
        }
    }
}
