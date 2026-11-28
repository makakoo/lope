//! Delegation to Python Lope (FR5, Spec 01 §5 step 4).
//!
//! Equivalent to the current `/usr/local/bin/lope` shim:
//! `PYTHONPATH="${LOPE_HOME:-$HOME/.lope}" exec python3 -m lope "$@"`.
//! `exec` replaces this process, so env, cwd, stdio, signals and the exit
//! status are Python's by construction.

use lope_core::{exit, paths};
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

pub const SYSTEM_PYTHON: &str = "/usr/bin/python3";

/// Interpreter: `LOPE_PYTHON`, then `/usr/bin/python3`, then `python3` on PATH.
pub fn interpreter() -> OsString {
    interpreter_from(std::env::var_os("LOPE_PYTHON"), Path::new(SYSTEM_PYTHON).is_file())
}

pub fn interpreter_from(lope_python: Option<OsString>, system_python_exists: bool) -> OsString {
    match lope_python.filter(|v| !v.is_empty()) {
        Some(p) => p,
        None if system_python_exists => OsString::from(SYSTEM_PYTHON),
        None => OsString::from("python3"),
    }
}

/// The command that delegation execs (also used by tests to spawn instead).
pub fn command(args: &[OsString]) -> Command {
    let mut cmd = Command::new(interpreter());
    cmd.arg("-m").arg("lope").args(args).env("PYTHONPATH", paths::lope_home());
    cmd
}

/// Replace this process with Python Lope. Returns only on failure, as an exit
/// code following the shell convention (127 not found, 126 not executable).
pub fn exec(args: &[OsString]) -> i32 {
    let mut cmd = command(args);
    #[cfg(unix)]
    {
        // Rust ignores SIGPIPE at startup and ignored signals survive exec; give
        // Python the default disposition, as a shell would.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        let err = cmd.exec();
        let program = cmd.get_program().to_string_lossy().into_owned();
        eprintln!("lope: cannot run Python Lope ({program} -m lope): {err}");
        match err.kind() {
            std::io::ErrorKind::NotFound => exit::NOT_FOUND,
            _ => exit::CANNOT_EXECUTE,
        }
    }
    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(status) => status.code().unwrap_or(1),
            Err(err) => {
                let program = cmd.get_program().to_string_lossy().into_owned();
                eprintln!("lope: cannot run Python Lope ({program} -m lope): {err}");
                match err.kind() {
                    std::io::ErrorKind::NotFound => exit::NOT_FOUND,
                    _ => exit::CANNOT_EXECUTE,
                }
            }
        }
    }
}

/// Delegate after stdin was consumed: feed the bytes back through a pipe
/// that becomes Python's stdin, then exec.
pub fn exec_with_stdin(args: &[OsString], bytes: &[u8]) -> i32 {
    #[cfg(unix)]
    {
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            eprintln!("lope: cannot create pipe for delegation");
            return exit::CANNOT_EXECUTE;
        }
        let (r, w) = (fds[0], fds[1]);
        let data = bytes.to_vec();
        // A writer process feeds the pipe so large inputs cannot deadlock exec.
        match unsafe { libc::fork() } {
            0 => {
                unsafe { libc::close(r) };
                let mut off = 0;
                while off < data.len() {
                    let n = unsafe { libc::write(w, data[off..].as_ptr() as *const libc::c_void, data.len() - off) };
                    if n <= 0 {
                        break;
                    }
                    off += n as usize;
                }
                unsafe { libc::_exit(0) };
            }
            pid if pid > 0 => {
                unsafe {
                    libc::close(w);
                    libc::dup2(r, 0);
                    libc::close(r);
                }
                exec(args)
            }
            _ => {
                eprintln!("lope: cannot fork for delegation");
                exit::CANNOT_EXECUTE
            }
        }
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        use std::process::Stdio;
        let mut cmd = command(args);
        cmd.stdin(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                let program = cmd.get_program().to_string_lossy().into_owned();
                eprintln!("lope: cannot run Python Lope ({program} -m lope): {err}");
                return match err.kind() {
                    std::io::ErrorKind::NotFound => exit::NOT_FOUND,
                    _ => exit::CANNOT_EXECUTE,
                };
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(bytes);
        }
        child.wait().map(|s| s.code().unwrap_or(1)).unwrap_or(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpreter_resolution() {
        assert_eq!(interpreter_from(Some("/opt/py".into()), true), "/opt/py");
        assert_eq!(interpreter_from(Some("".into()), true), SYSTEM_PYTHON);
        assert_eq!(interpreter_from(None, true), SYSTEM_PYTHON);
        assert_eq!(interpreter_from(None, false), "python3");
    }
}
