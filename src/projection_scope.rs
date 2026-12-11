use std::{
    env,
    ffi::{CString, OsStr},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use portable_pty::{Child, PtyPair, PtySize, native_pty_system};

use crate::projections::projection_command;

const HELPER_EXE: &str = "HARP_PROJECTION_HELPER_EXE";
const HELPER_GATE: &str = "HARP_PROJECTION_HELPER_GATE";
const HELPER_CWD: &str = "HARP_PROJECTION_HELPER_CWD";
const HELPER_PROGRAM: &str = "HARP_PROJECTION_HELPER_PROGRAM";
const AUTHORIZE: &str = "authorize";
const EXEC_RESULT: &str = "result";

pub(crate) struct ProjectionScope {
    name: String,
    systemctl: PathBuf,
    stopping: AtomicBool,
}

impl ProjectionScope {
    pub(crate) fn stop(&self) {
        if self.stopping.swap(true, Ordering::AcqRel) {
            return;
        }
        let name = self.name.clone();
        let systemctl = self.systemctl.clone();
        // Keep systemd calls off the server's request path, which holds the
        // session state lock.
        thread::spawn(move || {
            let _ = Command::new(systemctl)
                .args(["--user", "--no-block", "stop", &name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

struct StartupGate {
    directory: PathBuf,
}

impl StartupGate {
    fn new(id: u64) -> io::Result<Self> {
        let directory = std::path::absolute(env::temp_dir())?.join(format!("harp-{id:016x}"));
        DirBuilder::new().mode(0o700).create(&directory)?;
        let gate = Self { directory };
        for path in [gate.authorize_path(), gate.result_path()] {
            let path = CString::new(path.as_os_str().as_encoded_bytes())?;
            if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(gate)
    }

    fn authorize_path(&self) -> PathBuf {
        self.directory.join(AUTHORIZE)
    }

    fn result_path(&self) -> PathBuf {
        self.directory.join(EXEC_RESULT)
    }
}

impl Drop for StartupGate {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.authorize_path());
        let _ = fs::remove_file(self.result_path());
        let _ = fs::remove_dir(&self.directory);
    }
}

pub(crate) struct ScopedProjection {
    pub(crate) pty: PtyPair,
    pub(crate) child: Box<dyn Child + Send + Sync>,
    pub(crate) scope: Arc<ProjectionScope>,
}

pub(crate) fn launch(size: PtySize, program: &str, cwd: &Path) -> Result<Option<ScopedProjection>> {
    let mut random = [0; 8];
    if getrandom::fill(&mut random).is_err() {
        return Ok(None);
    }
    let id = u64::from_ne_bytes(random);
    let (Ok(helper), Ok(server_cwd), Ok(projection_cwd)) = (
        env::current_exe(),
        env::current_dir(),
        std::path::absolute(cwd),
    ) else {
        return Ok(None);
    };
    let Some(systemctl) = resolve_executable(OsStr::new("systemctl"), &server_cwd) else {
        return Ok(None);
    };
    let Ok(gate) = StartupGate::new(id) else {
        return Ok(None);
    };
    let Ok(mut exec_result) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(gate.result_path())
    else {
        return Ok(None);
    };
    if !projection_cwd.is_dir() {
        return Ok(None);
    }

    let scope = Arc::new(ProjectionScope {
        name: format!("harp-projection-{}-{id:016x}.scope", std::process::id()),
        systemctl,
        stopping: AtomicBool::new(false),
    });
    // Resolve the systemd tool using the server's PATH and working directory.
    let mut cmd = projection_command("systemd-run", &server_cwd);
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        "--send-sighup",
        "--collect",
        "--description=Harp projection",
        &format!("--unit={}", scope.name),
        "--",
        "/bin/sh",
        "-c",
        // Pass paths via the environment to preserve literal dollar signs.
        r#"exec -- "$HARP_PROJECTION_HELPER_EXE" "$@""#,
        "harp-projection-helper",
    ]);
    #[cfg(test)]
    cmd.args(["--exact", "projection_scope::tests::exec_helper"]);
    cmd.env(HELPER_EXE, helper);
    cmd.env(HELPER_GATE, &gate.directory);
    cmd.env(HELPER_CWD, projection_cwd);
    cmd.env(HELPER_PROGRAM, program);

    // Keep diagnostics from a failed systemd launch out of the fallback PTY.
    let pty = native_pty_system().openpty(size)?;
    let Ok(mut child) = pty.slave.spawn_command(cmd) else {
        return Ok(None);
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let authorize_path = gate.authorize_path();
    let mut authorize = loop {
        if Instant::now() >= deadline {
            cancel_launch(&scope, child.as_mut());
            return Ok(None);
        }
        match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&authorize_path)
        {
            Ok(file) => break file,
            // The helper has not reached its end of the FIFO yet.
            Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {}
            Err(_) => {
                cancel_launch(&scope, child.as_mut());
                return Ok(None);
            }
        }
        match child.try_wait() {
            Ok(Some(_)) => return Ok(None),
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(_) => {
                cancel_launch(&scope, child.as_mut());
                return Ok(None);
            }
        }
    };

    if Instant::now() >= deadline || authorize.write_all(&[1]).is_err() {
        cancel_launch(&scope, child.as_mut());
        return Ok(None);
    }
    drop(authorize);

    // The helper's result FIFO closes on exec. An errno means exec failed.
    // Once the launch has been authorized, a timeout is ambiguous and must
    // never trigger a second execution of the projection.
    let mut errno = [0; size_of::<i32>()];
    loop {
        match exec_result.read_exact(&mut errno) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(Some(ScopedProjection { pty, child, scope }));
            }
            Ok(()) => {
                let _ = child.wait();
                return Err(io::Error::from_raw_os_error(i32::from_ne_bytes(errno)))
                    .with_context(|| format!("could not launch projection {program:?}"));
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                cancel_launch(&scope, child.as_mut());
                return Err(err)
                    .context("could not confirm projection exec inside its systemd scope");
            }
        }
    }
}

fn cancel_launch(scope: &ProjectionScope, child: &mut dyn Child) {
    // Stop any scope the manager already created. A launcher waiting for the
    // startup gate has no permission to exec until it receives the go byte.
    scope.stop();
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn run_as_helper() -> Option<Result<()>> {
    env::var_os(HELPER_GATE).map(|directory| run_helper(Path::new(&directory)))
}

fn run_helper(directory: &Path) -> Result<()> {
    let cwd = env::var_os(HELPER_CWD).context("projection helper missing its working directory")?;
    let program = env::var_os(HELPER_PROGRAM).context("projection helper missing its program")?;
    let mut exec_result = OpenOptions::new()
        .write(true)
        .open(directory.join(EXEC_RESULT))?;
    let mut go = [0];
    File::open(directory.join(AUTHORIZE))?.read_exact(&mut go)?;
    anyhow::ensure!(go == [1], "projection launch was not authorized");

    let cwd = Path::new(&cwd);
    let errno = if let Some(executable) = resolve_executable(&program, cwd) {
        Command::new(executable)
            .arg0(&program)
            .current_dir(cwd)
            .env_remove(HELPER_EXE)
            .env_remove(HELPER_GATE)
            .env_remove(HELPER_CWD)
            .env_remove(HELPER_PROGRAM)
            .exec()
            .raw_os_error()
            .unwrap_or(libc::EINVAL)
    } else {
        libc::ENOENT
    };
    exec_result.write_all(&errno.to_ne_bytes())?;
    Ok(())
}

fn resolve_executable(program: &OsStr, cwd: &Path) -> Option<PathBuf> {
    // Match portable-pty's working directory and PATH rules. Spell out the
    // selected executable so Command::exec uses the same argv[0] as a PTY spawn.
    let path = Path::new(program);
    if path.is_absolute()
        || matches!(
            path.components().next(),
            Some(Component::CurDir | Component::ParentDir)
        )
    {
        return Some(cwd.join(path));
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|entry| cwd.join(entry).join(path))
        .find(|candidate| {
            !candidate.is_dir()
                && CString::new(candidate.as_os_str().as_encoded_bytes())
                    .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 })
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn exec_helper() {
        if let Some(result) = super::run_as_helper() {
            result.unwrap();
        }
    }
}
