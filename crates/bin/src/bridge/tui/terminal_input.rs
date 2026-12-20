//! Single owner of terminal input, including the post-draw approval fence.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event};
use tokio::sync::mpsc;

pub(super) enum Input {
    Event(Event),
    Drained(u64),
}

pub(super) struct TerminalInput {
    rx: mpsc::Receiver<io::Result<Input>>,
    fence: Arc<AtomicU64>,
    reader: Option<thread::JoinHandle<()>>,
    #[cfg(unix)]
    wake: Option<unix::Wake>,
}

impl TerminalInput {
    #[cfg(test)]
    pub(super) fn controlled() -> (Self, mpsc::Sender<io::Result<Input>>, Arc<AtomicU64>) {
        let (tx, rx) = mpsc::channel(32);
        let fence = Arc::new(AtomicU64::new(0));
        let input = Self {
            rx,
            fence: Arc::clone(&fence),
            reader: None,
            #[cfg(unix)]
            wake: None,
        };
        (input, tx, fence)
    }

    pub(super) fn new() -> io::Result<Self> {
        let (tx, rx) = mpsc::channel(32);
        let fence = Arc::new(AtomicU64::new(0));
        let request = Arc::clone(&fence);
        #[cfg(unix)]
        let (wake, mut idle) = unix::Idle::new()?;
        let reader = thread::Builder::new()
            .name("chaz-tui-input".into())
            .spawn(move || {
                let mut delivered = 0;
                while !tx.is_closed() {
                    // Sample the request BEFORE polling. An older empty poll
                    // cannot vouch for a frame drawn while it was in progress.
                    let requested = request.load(Ordering::Acquire);
                    // Zero skips crossterm's parser queue on Unix. Probe it before
                    // sleeping and again after each wake, even if the tty is empty.
                    #[cfg(unix)]
                    let wait = Duration::from_millis(1);
                    #[cfg(not(unix))]
                    let wait = Duration::from_millis(if requested == delivered { 10 } else { 1 });
                    let input = match event::poll(wait) {
                        Ok(true) => event::read().map(Input::Event),
                        Ok(false) if requested != delivered => {
                            delivered = requested;
                            Ok(Input::Drained(requested))
                        }
                        Ok(false) => {
                            #[cfg(unix)]
                            if !tx.is_closed()
                                && let Err(err) = idle.wait()
                            {
                                let _ = tx.blocking_send(Err(err));
                                break;
                            }
                            continue;
                        }
                        Err(err) => Err(err),
                    };
                    let failed = input.is_err();
                    // FIFO places the fence behind every buffered event, including
                    // events already read but not yet dispatched by the main loop.
                    if tx.blocking_send(input).is_err() || failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            rx,
            fence,
            reader: Some(reader),
            #[cfg(unix)]
            wake: Some(wake),
        })
    }

    pub(super) fn fence(&self) -> u64 {
        let requested = self.fence.fetch_add(1, Ordering::Release) + 1;
        #[cfg(unix)]
        if let Some(wake) = &self.wake {
            wake.notify();
        }
        requested
    }

    pub(super) async fn next(&mut self) -> io::Result<Input> {
        self.rx
            .recv()
            .await
            .unwrap_or_else(|| Err(io::Error::other("terminal input closed")))
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.rx.close();
        #[cfg(unix)]
        drop(self.wake.take());
        if let Some(reader) = self.reader.take() {
            // Crossterm checks its timeout outside an inner read loop. A tty
            // continuously supplying an incomplete sequence can keep it there.
            // Detach rather than hold up terminal restoration in that case.
            let deadline = Instant::now() + Duration::from_millis(100);
            while !reader.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::fd::{AsFd, OwnedFd};
    use rustix::io::Errno;
    use rustix::termios::{OptionalActions, SpecialCodeIndex, isatty, tcgetattr, tcsetattr};
    use signal_hook::{SigId, consts::SIGWINCH, low_level};

    pub(super) struct Wake {
        socket: UnixStream,
        resize: SigId,
    }

    impl Wake {
        pub(super) fn notify(&self) {
            // A full socket is already readable. Retry EINTR so publishing a
            // request just before the reader sleeps cannot lose the wake.
            while matches!((&self.socket).write(&[1]), Err(e) if e.kind() == io::ErrorKind::Interrupted)
            {
            }
        }
    }

    impl Drop for Wake {
        fn drop(&mut self) {
            // EOF wakes poll even if the signal handler still owns its clone.
            let _ = self.socket.shutdown(Shutdown::Write);
            low_level::unregister(self.resize);
        }
    }

    pub(super) struct Idle {
        tty: OwnedFd,
        socket: UnixStream,
    }

    impl Idle {
        pub(super) fn new() -> io::Result<(Wake, Self)> {
            let stdin = io::stdin();
            let tty = if isatty(&stdin) {
                stdin.as_fd().try_clone_to_owned()?
            } else {
                File::options()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")?
                    .into()
            };
            // Raw mode is already active and the terminal guard restores it.
            // VMIN/VTIME=0 lets crossterm's use-dev-tty backend leave its inner
            // read loop when an incomplete sequence runs out of bytes.
            let mut mode = tcgetattr(&tty)?;
            mode.special_codes[SpecialCodeIndex::VMIN] = 0;
            mode.special_codes[SpecialCodeIndex::VTIME] = 0;
            tcsetattr(&tty, OptionalActions::Now, &mode)?;

            let (socket, sender) = UnixStream::pair()?;
            socket.set_nonblocking(true)?;
            sender.set_nonblocking(true)?;
            // Initialize crossterm's SIGWINCH handler first (zero does not read
            // the tty). Signal-hook runs it before our outer idle wake handler.
            crossterm::event::poll(Duration::ZERO)?;
            let resize = low_level::pipe::register(SIGWINCH, sender.try_clone()?)?;
            Ok((
                Wake {
                    socket: sender,
                    resize,
                },
                Self { tty, socket },
            ))
        }

        pub(super) fn wait(&mut self) -> io::Result<()> {
            let mut fds = [
                PollFd::new(&self.tty, PollFlags::IN),
                PollFd::new(&self.socket, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => return Ok(()),
                Err(err) => return Err(err.into()),
            }
            if fds[0]
                .revents()
                .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
            {
                return Err(io::Error::other("terminal input tty disconnected"));
            }
            if fds[1].revents().contains(PollFlags::IN) {
                // One bounded read is enough. Any leftover notices keep poll
                // readable, and the next iteration samples the fence afresh.
                match self.socket.read(&mut [0; 1024]) {
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }
}
