//! Connecting to the session's sockets without ever waiting for long.

use std::io::{self, BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_millis(20);

/// One moment by which everything that starts has to have answered.
#[derive(Clone, Copy, Debug)]
pub(super) struct Deadline(Instant);

impl Deadline {
    pub(super) fn after(time: Duration) -> Self {
        Self(Instant::now() + time)
    }

    pub(super) fn left(self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }
}

/// A plain `connect` waits for as long as a server that stopped accepting has
/// a full queue. This tries again until `deadline`.
pub(super) fn connect(path: &Path, deadline: Deadline) -> io::Result<UnixStream> {
    loop {
        match try_connect(path) {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && !deadline.left().is_zero() =>
            {
                std::thread::sleep(RETRY.min(deadline.left()));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::ErrorKind::TimedOut.into());
            }
            result => return result,
        }
    }
}

fn try_connect(path: &Path) -> io::Result<UnixStream> {
    // SAFETY: sockaddr_un is plain data, for which zeroes are valid.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    // The last byte stays zero.
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    // SAFETY: plain system calls; the descriptor is owned as soon as it is
    // known to be one, and `address` is a whole sockaddr_un.
    unsafe {
        let kind = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let fd = libc::socket(libc::AF_UNIX, kind, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = OwnedFd::from_raw_fd(fd);
        let length = size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if libc::connect(socket.as_raw_fd(), (&raw const address).cast(), length) < 0 {
            return Err(io::Error::last_os_error());
        }
        let stream = UnixStream::from(socket);
        stream.set_nonblocking(false)?;
        Ok(stream)
    }
}

/// Reads one line, however slowly it drips in, until `deadline` if there is
/// one. A line longer than `limit` is an error.
pub(super) fn read_line(
    stream: &mut BufReader<UnixStream>,
    limit: usize,
    deadline: Option<Deadline>,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        if let Some(deadline) = deadline {
            let left = deadline.left();
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            stream.get_ref().set_read_timeout(Some(left))?;
        }
        let read = match stream.fill_buf() {
            Ok([]) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let end = read.iter().position(|&byte| byte == b'\n');
        let taken = end.map_or(read.len(), |end| end + 1);
        line.extend_from_slice(&read[..end.unwrap_or(taken)]);
        stream.consume(taken);
        if line.len() > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if end.is_some() {
            return Ok(line);
        }
    }
}

/// The process at the other end.
pub(super) fn peer_pid(stream: &UnixStream) -> Option<i32> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `peer` has the size passed and outlives the call.
    let answered = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut length,
        )
    };
    (answered == 0 && peer.pid > 0).then_some(peer.pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_server_that_stopped_accepting_is_given_up_on() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("full");
        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: a plain system call on a live socket; it shortens the queue.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let mut waiting = Vec::new();
        while let Ok(stream) = try_connect(&path) {
            waiting.push(stream);
        }
        let started = Instant::now();
        let error = connect(&path, Deadline::after(Duration::from_millis(100))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        let missing = connect(
            &directory.path().join("none"),
            Deadline::after(Duration::ZERO),
        );
        assert_eq!(missing.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_line_that_drips_in_or_never_ends_is_given_up_on() {
        use std::io::Write;
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut ours = BufReader::new(ours);
        theirs.write_all(b"one\ntwo\n").unwrap();
        let soon = || Some(Deadline::after(Duration::from_millis(150)));
        assert_eq!(read_line(&mut ours, 3, soon()).unwrap(), b"one");
        assert_eq!(read_line(&mut ours, 3, None).unwrap(), b"two");
        theirs.write_all(b"four\n").unwrap();
        let long = read_line(&mut ours, 3, None).unwrap_err();
        assert_eq!(long.kind(), io::ErrorKind::InvalidData);
        let drip = std::thread::spawn(move || {
            for _ in 0..20 {
                let _ = theirs.write_all(b"x");
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        assert!(read_line(&mut ours, 1_000, soon()).is_err());
        assert!(started.elapsed() < Duration::from_millis(390));
        drip.join().unwrap();
    }

    #[test]
    fn the_peer_is_known() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("socket");
        let _listener = UnixListener::bind(&path).unwrap();
        let stream = connect(&path, Deadline::after(Duration::from_secs(1))).unwrap();
        assert_eq!(peer_pid(&stream), Some(std::process::id() as i32));
    }
}
