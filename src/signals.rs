//! Holds back termination signals while the card's flash bus is taken.

#[cfg(target_os = "linux")]
pub use linux::SignalHold;

/// Only Linux reaches a real card, so elsewhere there is nothing to hold.
#[cfg(not(target_os = "linux"))]
pub struct SignalHold;

#[cfg(not(target_os = "linux"))]
impl SignalHold {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self)
    }
}

/// Hold the signals until the program has ended. Used from the first write on, so that a
/// Ctrl-C during the write cannot end the program before it has printed the result.
pub fn hold_until_exit() -> std::io::Result<()> {
    let _ = std::mem::ManuallyDrop::new(SignalHold::new()?);
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{io, mem::MaybeUninit, ptr};

    const HELD: [libc::c_int; 5] = [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGTSTP,
    ];

    /// While this value exists, Ctrl-C, a closed terminal or a plain `kill` wait.
    /// A process that dies in the middle would leave the bus requested and the
    /// flash selected. Every wait on the card has a timeout, so the hold is short.
    pub struct SignalHold {
        previous: libc::sigset_t,
    }

    impl SignalHold {
        pub fn new() -> io::Result<Self> {
            let mut held = MaybeUninit::uninit();
            let mut previous = MaybeUninit::uninit();
            // SAFETY: sigemptyset initialises `held` before any other use, and
            // pthread_sigmask initialises `previous` when it returns 0.
            unsafe {
                libc::sigemptyset(held.as_mut_ptr());
                for signal in HELD {
                    libc::sigaddset(held.as_mut_ptr(), signal);
                }
                match libc::pthread_sigmask(libc::SIG_BLOCK, held.as_ptr(), previous.as_mut_ptr()) {
                    0 => Ok(Self {
                        previous: previous.assume_init(),
                    }),
                    code => Err(io::Error::from_raw_os_error(code)),
                }
            }
        }
    }

    impl Drop for SignalHold {
        fn drop(&mut self) {
            // SAFETY: `previous` is the mask pthread_sigmask returned in `new`.
            unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, ptr::null_mut());
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_termination_signal_waits_while_held() {
            let hold = SignalHold::new().unwrap();
            let mut pending = MaybeUninit::uninit();
            let mut taken = 0;
            // SAFETY: plain libc calls on initialised or output-only values. The
            // signal goes to this thread only and is consumed before the hold ends.
            unsafe {
                assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGTERM), 0);
                assert_eq!(libc::sigpending(pending.as_mut_ptr()), 0);
                let pending = pending.assume_init();
                assert_eq!(libc::sigismember(&pending, libc::SIGTERM), 1);
                assert_eq!(libc::sigwait(&pending, &mut taken), 0);
            }
            assert_eq!(taken, libc::SIGTERM);
            drop(hold);
        }
    }
}
