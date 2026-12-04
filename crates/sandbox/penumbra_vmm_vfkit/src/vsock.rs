//! Guest-initiated vsock on vfkit (`listen` mode): a connection from the guest to port `P`
//! arrives as a connection to the Unix socket named for the port, which the host listens on.

use penumbra_microvm::{VmStream, VmmError, VsockListener};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

fn io(e: impl std::fmt::Display) -> VmmError {
    VmmError::Io(e.to_string())
}

#[derive(Debug)]
pub(crate) struct UnixVsockListener {
    pub(crate) inner: UnixListener,
}

impl VsockListener for UnixVsockListener {
    fn accept(&mut self, timeout: Duration) -> Result<Option<Box<dyn VmStream>>, VmmError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.inner.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).map_err(io)?;
                    return Ok(Some(Box::new(UnixVmStream(stream))));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(io(e)),
            }
        }
    }
}

#[derive(Debug)]
struct UnixVmStream(UnixStream);

impl Read for UnixVmStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for UnixVmStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl VmStream for UnixVmStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<(), VmmError> {
        self.0.set_read_timeout(timeout).map_err(io)
    }
}
