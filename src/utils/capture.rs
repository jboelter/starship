use process_control::{ChildExt, Control};
use std::io::{self, Read};
use std::process::{Child, Output};
use std::time::{Duration, Instant};

// process_control 5.2 joins its output reader without a timeout once the
// child exits. Drain both pipes here instead. A descendant may keep either
// writer open, so success requires EOF on both within the same budget.
pub(crate) fn wait(
    mut child: Child,
    start: Instant,
    limit: Option<Duration>,
) -> io::Result<Option<Output>> {
    let Some(limit) = limit else {
        return child.wait_with_output().map(Some);
    };
    drop(child.stdin.take());
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let drained = drain(&mut child, &mut stdout, &mut stderr, start, limit);
    if !matches!(drained, Ok(true)) {
        // Only the immediate child belongs to us. Dropping our pipe ends
        // releases all reader resources even if a helper stays alive.
        if child.try_wait()?.is_none() {
            child.kill()?;
            child.wait()?;
        }
        return drained.map(|_| None);
    }
    let status = child
        .controlled()
        .time_limit(limit.saturating_sub(start.elapsed()))
        .terminate_for_timeout()
        .wait()?;
    Ok(status.map(|status| Output {
        status: status.into_std_lossy(),
        stdout,
        stderr,
    }))
}

fn drain(
    child: &mut Child,
    stdout: &mut Vec<u8>,
    stderr: &mut Vec<u8>,
    start: Instant,
    limit: Duration,
) -> io::Result<bool> {
    let mut buf = [0; 16384];
    while child.stdout.is_some() || child.stderr.is_some() {
        let remaining = limit.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(false);
        }
        let [out, err] = ready(child, remaining)?;
        // One bounded read per ready stream keeps a busy writer from
        // starving the other pipe or postponing the deadline check.
        read_chunk(&mut child.stdout, stdout, out, &mut buf)?;
        read_chunk(&mut child.stderr, stderr, err, &mut buf)?;
    }
    Ok(true)
}

fn read_chunk(
    pipe: &mut Option<impl Read>,
    output: &mut Vec<u8>,
    available: Option<usize>,
    buf: &mut [u8],
) -> io::Result<()> {
    if let (Some(reader), Some(n)) = (pipe.as_mut(), available) {
        if n == 0 {
            *pipe = None;
            return Ok(());
        }
        let len = n.min(buf.len());
        match reader.read(&mut buf[..len]) {
            Ok(0) => *pipe = None,
            Ok(n) => output.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn ready(child: &Child, remaining: Duration) -> io::Result<[Option<usize>; 2]> {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    let pipes = [
        child.stdout.as_ref().map(AsFd::as_fd),
        child.stderr.as_ref().map(AsFd::as_fd),
    ];
    let mut fds = pipes
        .iter()
        .flatten()
        .map(|fd| PollFd::new(*fd, PollFlags::POLLIN))
        .collect::<Vec<_>>();
    let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);
    match poll(&mut fds, timeout) {
        Ok(_) => (),
        Err(nix::errno::Errno::EINTR) => return Ok([None; 2]),
        Err(e) => return Err(e.into()),
    }
    // POLLHUP can accompany buffered data. Read until EOF in that case too.
    let mut sizes = [None; 2];
    let open = sizes
        .iter_mut()
        .zip(pipes)
        .filter(|(_, pipe)| pipe.is_some());
    for ((size, _), fd) in open.zip(fds) {
        if fd.any() == Some(true) {
            *size = Some(usize::MAX);
        }
    }
    Ok(sizes)
}

#[cfg(windows)]
fn ready(child: &Child, remaining: Duration) -> io::Result<[Option<usize>; 2]> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::{ERROR_BROKEN_PIPE, HANDLE},
        System::Pipes::PeekNamedPipe,
    };
    fn peek(pipe: Option<&impl AsRawHandle>) -> io::Result<Option<usize>> {
        let Some(pipe) = pipe else { return Ok(None) };
        let mut size = 0;
        // SAFETY: the borrowed handle remains open and size is writable.
        // We are the only reader, so these bytes stay available until read.
        match unsafe {
            PeekNamedPipe(
                HANDLE(pipe.as_raw_handle()),
                None,
                0,
                None,
                Some(&mut size),
                None,
            )
        } {
            Ok(()) => Ok((size != 0).then_some(size as usize)),
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(Some(0)),
            Err(e) => Err(e.into()),
        }
    }
    let sizes = [peek(child.stdout.as_ref())?, peek(child.stderr.as_ref())?];
    if sizes == [None; 2] {
        std::thread::sleep(remaining.min(Duration::from_millis(1)));
    }
    Ok(sizes)
}
