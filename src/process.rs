use std::io::{self, Read};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Capture a command and reap its process group before joining pipe readers.
/// None is used when the command itself enforces the deadline.
pub fn group_output(cmd: &mut Command, deadline: Option<Instant>) -> io::Result<Output> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    std::thread::scope(|scope| {
        let out = scope.spawn(|| drain(stdout));
        let err = scope.spawn(|| drain(stderr));
        let status = if let Some(end) = deadline {
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Err(e) => break Err(e),
                    Ok(None) => {}
                }
                let remaining = end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        } else {
            child.wait()
        };

        // Descendants can still hold the pipes open after their parent exits.
        #[cfg(unix)]
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(Output {
            status: status?,
            stdout: out
                .join()
                .map_err(|_| io::Error::other("stdout reader panicked"))??,
            stderr: err
                .join()
                .map_err(|_| io::Error::other("stderr reader panicked"))??,
        })
    })
}

fn drain(pipe: Option<impl Read>) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut buf)?;
    }
    Ok(buf)
}
