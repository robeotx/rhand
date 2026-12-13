//! Signal a process through a pidfd (Linux 5.3+), so a signal can never land on a
//! different process that reused the pid between the identity check and the kill.
//! A pidfd keeps naming the process it was opened on: once that
//! process is gone, `pidfd_send_signal` fails with ESRCH instead of hitting a
//! newcomer with the same number.

use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::io::AsRawFd;

pub(crate) struct Pidfd {
    pub pid: u32,
    fd: OwnedFd,
}

impl Pidfd {
    pub(crate) fn open(pid: u32) -> std::io::Result<Pidfd> {
        let pid_t = libc::pid_t::try_from(pid)
            .map_err(|_| std::io::Error::other(format!("pid {pid} out of range")))?;
        let rc = unsafe { libc::syscall(libc::SYS_pidfd_open, pid_t, 0) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Pidfd {
            pid,
            fd: unsafe { OwnedFd::from_raw_fd(rc as i32) },
        })
    }

    /// `Ok` when the signal was delivered (signal 0: the process still exists,
    /// possibly as a zombie). ESRCH once it has been reaped.
    pub(crate) fn signal(&self, sig: libc::c_int) -> std::io::Result<()> {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}
