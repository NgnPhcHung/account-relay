use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sig {
    Usr1,
    Usr2,
    Term,
    Hup,
    Int,
    Kill,
}

impl Sig {
    pub fn raw(self) -> i32 {
        match self {
            Sig::Usr1 => libc::SIGUSR1,
            Sig::Usr2 => libc::SIGUSR2,
            Sig::Term => libc::SIGTERM,
            Sig::Hup => libc::SIGHUP,
            Sig::Int => libc::SIGINT,
            Sig::Kill => libc::SIGKILL,
        }
    }
}

/// pid <= 0 would signal a process group or every process, so it is refused.
#[allow(unsafe_code)]
pub fn send_signal(pid: i32, sig: Sig) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // SAFETY: kill takes plain integers and touches no memory.
    if unsafe { libc::kill(pid, sig.raw()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_positive_pid_is_refused() {
        assert!(send_signal(0, Sig::Usr1).is_err());
        assert!(send_signal(-1, Sig::Usr1).is_err());
    }
}
