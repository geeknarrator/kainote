use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

const STDERR_CAP: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub struct ProcSpec<'a> {
    pub program: &'a str,
    pub args: &'a [&'a str],
    pub cwd: Option<&'a Path>,
    pub clear_env: bool,
    pub env: &'a [(&'a str, &'a str)],
}

pub struct ProcOutput {
    pub code: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    if let Ok(pgid) = i32::try_from(pid) {
        if pgid > 0 {
            // SAFETY: Child is spawned with `process_group(0)`, so `pgid == pid` is its own
            // process group; negative pid sends SIGKILL to every process in that group.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

pub fn run(
    spec: &ProcSpec<'_>,
    stdin: &[u8],
    timeout: Duration,
    max_out: usize,
) -> Result<ProcOutput> {
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = spec.cwd {
        cmd.current_dir(dir);
    }
    if spec.clear_env {
        cmd.env_clear();
    }
    cmd.envs(spec.env.iter().copied());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn process `{}`", spec.program))?;
    let pid = child.id();

    // Guards against signalling `-(pid as i32)` after `child` has already been reaped.
    let child_alive = Arc::new(Mutex::new(true));

    let child_stdin = child.stdin.take();
    let stdin_writer = if !stdin.is_empty() {
        let input = stdin.to_vec();
        Some(thread::spawn(move || {
            if let Some(mut pipe) = child_stdin {
                // Child may exit before consuming all stdin; broken pipe is harmless.
                let _ = pipe.write_all(&input);
                // Flush failure on early child exit is harmless; dropping `pipe` closes stdin.
                let _ = pipe.flush();
            }
        }))
    } else {
        drop(child_stdin);
        None
    };

    let child_stdout = child
        .stdout
        .take()
        .context("spawned child missing piped stdout")?;
    let child_stderr = child
        .stderr
        .take()
        .context("spawned child missing piped stderr")?;

    let overflowed = Arc::new(AtomicBool::new(false));
    let overflowed_out = Arc::clone(&overflowed);
    let alive_for_out = Arc::clone(&child_alive);

    let stdout_reader = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        let limit = (max_out as u64).saturating_add(1);
        let read_res = child_stdout.take(limit).read_to_end(&mut buf);
        if buf.len() > max_out {
            overflowed_out.store(true, Ordering::SeqCst);
            #[cfg(unix)]
            {
                let guard = alive_for_out.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    kill_process_group(pid);
                }
            }
            buf.truncate(max_out);
        }
        read_res?;
        Ok(buf)
    });

    let stderr_reader = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut pipe = child_stderr;
        pipe.by_ref()
            .take(STDERR_CAP as u64)
            .read_to_end(&mut buf)?;
        // Drain excess stderr so a chatty child never blocks on a full OS pipe buffer.
        let _ = std::io::copy(&mut pipe, &mut std::io::sink());
        Ok(buf)
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        {
            let mut alive = child_alive.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(status) = child
                .try_wait()
                .with_context(|| format!("failed polling process `{}`", spec.program))?
            {
                *alive = false;
                break status;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                #[cfg(unix)]
                if *alive {
                    kill_process_group(pid);
                }
                #[cfg(not(unix))]
                {
                    // Best-effort process kill on non-Unix platforms when timeout expires.
                    let _ = child.kill();
                }
                let reaped = child.wait().with_context(|| {
                    format!("failed reaping timed-out process `{}`", spec.program)
                })?;
                *alive = false;
                break reaped;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(POLL_INTERVAL));
    };

    if let Some(writer) = stdin_writer {
        // Writer thread never panics; joining ensures pipe resources are cleaned up.
        let _ = writer.join();
    }
    let stdout_res = stdout_reader
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader thread panicked for `{}`", spec.program))?;
    let stderr_res = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("stderr reader thread panicked for `{}`", spec.program))?;

    if timed_out {
        bail!("process `{}` timed out after {:?}", spec.program, timeout);
    }
    if overflowed.load(Ordering::SeqCst) {
        bail!(
            "process `{}` stdout exceeded {} bytes",
            spec.program,
            max_out
        );
    }

    let stdout =
        stdout_res.with_context(|| format!("failed reading stdout of `{}`", spec.program))?;
    let stderr =
        stderr_res.with_context(|| format!("failed reading stderr of `{}`", spec.program))?;

    Ok(ProcOutput {
        code: status.code(),
        success: status.success(),
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_command_with_stdin_roundtrip_and_env_isolation() {
        let spec = ProcSpec {
            program: "sh",
            args: &["-c", "printf '%s:' \"$CUSTOM_VAR\"; cat"],
            cwd: None,
            clear_env: true,
            env: &[("CUSTOM_VAR", "hello"), ("PATH", "/usr/bin:/bin")],
        };
        let out = run(&spec, b"world", Duration::from_secs(5), 4096).unwrap();
        assert!(out.success);
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, b"hello:world");
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn captures_nonzero_exit_and_stderr() {
        let spec = ProcSpec {
            program: "sh",
            args: &["-c", "printf 'bad input\\n' >&2; exit 42"],
            cwd: None,
            clear_env: false,
            env: &[],
        };
        let out = run(&spec, &[], Duration::from_secs(5), 4096).unwrap();
        assert!(!out.success);
        assert_eq!(out.code, Some(42));
        assert_eq!(out.stderr, b"bad input\n");
    }

    #[test]
    fn timeout_kills_entire_process_group_promptly() {
        let start = Instant::now();
        let spec = ProcSpec {
            program: "sh",
            args: &["-c", "sleep 30 & wait"],
            cwd: None,
            clear_env: false,
            env: &[],
        };
        let err = run(&spec, &[], Duration::from_millis(80), 4096)
            .err()
            .expect("expected timeout error");
        let elapsed = start.elapsed();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err:#}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "process group kill took too long: {elapsed:?}"
        );
    }

    #[test]
    fn stdout_overflow_kills_process_and_errors() {
        let start = Instant::now();
        let spec = ProcSpec {
            program: "yes",
            args: &["overflow-line"],
            cwd: None,
            clear_env: false,
            env: &[],
        };
        let err = run(&spec, &[], Duration::from_secs(10), 1024)
            .err()
            .expect("expected stdout overflow error");
        let elapsed = start.elapsed();
        assert!(
            err.to_string().contains("stdout exceeded 1024 bytes"),
            "unexpected error: {err:#}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "overflow kill took too long: {elapsed:?}"
        );
    }
}
