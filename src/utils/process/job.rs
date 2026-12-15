use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::{ChildExt, CommandExt};
use std::process::{Child, Command};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::{
    JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT,
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    },
    Threading::{CREATE_SUSPENDED, ResumeThread},
};

/// Closing the only job handle kills all members unless disarmed after a normal exit.
pub struct ChildProcessGuard(Option<OwnedHandle>);

impl ChildProcessGuard {
    pub fn disarm(&mut self) {
        if let Some(job) = self.0.take() {
            // Surviving helpers may still need to explicitly break away.
            if let Err(err) = set_job_limits(&job, JOB_OBJECT_LIMIT_BREAKAWAY_OK) {
                log::warn!("Failed to disarm Windows job, remaining processes will exit: {err}");
            }
        }
    }
}

pub fn spawn(
    command: &mut Command,
    windows_job_objects: bool,
) -> io::Result<(Child, ChildProcessGuard)> {
    if !windows_job_objects {
        return command
            .spawn()
            .map(|child| (child, ChildProcessGuard(None)));
    }
    let job = match create_job() {
        Ok(job) => job,
        Err(err) => {
            log::debug!("Cannot create Windows job: {err}");
            return command
                .spawn()
                .map(|child| (child, ChildProcessGuard(None)));
        }
    };
    // Attach before the first instruction, even for fast launchers.
    let result = command.creation_flags(CREATE_SUSPENDED.0).spawn();
    command.creation_flags(0);
    let mut child = result?;
    let assignment = unsafe {
        AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle()))
    };
    #[allow(
        clippy::incompatible_msrv,
        reason = "Opt-in Windows jobs require Rust 1.100"
    )]
    let thread = child.main_thread_handle();
    if unsafe { ResumeThread(HANDLE(thread.as_raw_handle())) } == u32::MAX {
        let err = io::Error::last_os_error();
        if child.kill().is_ok() {
            let _ = child.wait();
        }
        return Err(err);
    }
    // A restrictive outer job can prevent nesting. Resume before logging the fallback.
    if let Err(err) = assignment {
        log::debug!("Cannot attach Windows job: {err}");
        return Ok((child, ChildProcessGuard(None)));
    }
    Ok((child, ChildProcessGuard(Some(job))))
}

fn create_job() -> windows::core::Result<OwnedHandle> {
    let raw = unsafe { CreateJobObjectW(None, None)? };
    // CreateJobObjectW returns a new, non-inheritable handle owned by this caller.
    let job = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    // Allow explicit breakaway only. Detached and suspended descendants stay in the job.
    set_job_limits(
        &job,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    )?;
    Ok(job)
}

fn set_job_limits(job: &OwnedHandle, flags: JOB_OBJECT_LIMIT) -> windows::core::Result<()> {
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = flags;
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::{create_command, exec_timeout, read_file};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use std::{env, fs, thread};
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            JobObjects::{JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, QueryInformationJobObject},
            Threading::{
                CREATE_BREAKAWAY_FROM_JOB, DETACHED_PROCESS, OpenProcess, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
            },
        },
    };

    fn launcher() -> Command {
        let mut cmd = create_command(env::current_exe().unwrap()).unwrap();
        cmd.args(["--exact", "utils::process::job::tests::launch_helper"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    // Re-enter the test binary to reproduce two launchers without requiring Python or CMake.
    #[test]
    fn launch_helper() {
        if env::var_os("STARSHIP_TEST_JOB_LEAF").is_some() {
            thread::sleep(Duration::from_secs(10));
            return;
        }
        let Some(path) = env::var_os("STARSHIP_TEST_JOB_PID") else {
            return;
        };
        if env::var_os("STARSHIP_TEST_JOB_INNER").is_none() {
            let mut inner = launcher()
                .env("STARSHIP_TEST_JOB_INNER", "1")
                .spawn()
                .unwrap();
            inner.wait().unwrap();
            return;
        }
        let flags = DETACHED_PROCESS
            | if env::var_os("STARSHIP_TEST_JOB_BREAKAWAY").is_some() {
                // Bound the lifetime of a process that deliberately leaves our test job.
                CREATE_BREAKAWAY_FROM_JOB
            } else {
                CREATE_SUSPENDED
            };
        let mut leaf = launcher()
            .env("STARSHIP_TEST_JOB_LEAF", "1")
            .creation_flags(flags.0)
            .spawn()
            .unwrap();
        fs::write(path, leaf.id().to_string()).unwrap();
        // Hold the startup window open until the parent is terminated.
        if leaf.try_wait().unwrap().is_none() {
            thread::sleep(Duration::from_secs(10));
            let _ = leaf.kill();
        }
        let _ = leaf.wait();
    }

    fn check_detached_leaf(breakaway: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leaf.pid");
        let mut cmd = launcher();
        cmd.env_remove("STARSHIP_TEST_JOB_BREAKAWAY")
            .env_remove("STARSHIP_TEST_JOB_LEAF")
            .env_remove("STARSHIP_TEST_JOB_INNER");
        cmd.env("STARSHIP_TEST_JOB_PID", &path);
        if breakaway {
            cmd.env("STARSHIP_TEST_JOB_BREAKAWAY", "1");
        }
        let (mut root, guard) = spawn(&mut cmd, true).unwrap();
        assert!(guard.0.is_some());
        let start = Instant::now();
        let pid = loop {
            if let Some(pid) = read_file(&path).ok().and_then(|s| s.parse().ok()) {
                break pid;
            }
            assert!(
                root.try_wait().unwrap().is_none(),
                "launcher exited before creating leaf"
            );
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "leaf did not start"
            );
            thread::sleep(Duration::from_millis(10));
        };
        let leaf =
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) }.unwrap();
        let before = unsafe { WaitForSingleObject(leaf, 0) };
        // process_control terminates the immediate child first, then the guard drops.
        root.kill().unwrap();
        root.wait().unwrap();
        drop(guard);
        let after = unsafe { WaitForSingleObject(leaf, if breakaway { 200 } else { 2000 }) };
        if after != WAIT_OBJECT_0 {
            unsafe { TerminateProcess(leaf, 1) }.unwrap();
        }
        unsafe { CloseHandle(leaf) }.unwrap();
        assert_eq!(before, WAIT_TIMEOUT);
        assert_eq!(
            after,
            if breakaway {
                WAIT_TIMEOUT
            } else {
                WAIT_OBJECT_0
            }
        );
    }

    #[test]
    fn jobs_require_explicit_config_opt_in() {
        use crate::configs::StarshipRootConfig;

        for (toml, enabled) in [
            ("", false),
            ("windows_job_objects = false", false),
            ("windows_job_objects = true", true),
        ] {
            let config: StarshipRootConfig = toml::from_str(toml).unwrap();
            let (mut child, mut guard) =
                spawn(&mut launcher(), config.windows_job_objects).unwrap();
            assert!(child.wait().unwrap().success());
            assert_eq!(guard.0.is_some(), enabled);
            guard.disarm();
        }
    }

    #[test]
    fn suspended_detached_leaf_dies_with_job() {
        check_detached_leaf(false);
    }

    #[test]
    fn explicit_breakaway_survives_job() {
        check_detached_leaf(true);
    }

    #[test]
    fn exec_timeout_terminates_grandchild_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let pid_path = pid_file.to_string_lossy().replace('\'', "''");

        let script = format!(
            "$p = Start-Process ping.exe -NoNewWindow -PassThru -ArgumentList '-n','30','127.0.0.1'; \
             [IO.File]::WriteAllText('{pid_path}', $p.Id.ToString()); \
             Start-Sleep -Seconds 30"
        );

        let mut cmd = create_command("powershell.exe").unwrap();
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);

        let output = exec_timeout(&mut cmd, Duration::from_secs(3), true);
        assert!(
            output.is_none(),
            "expected timed-out command to return None"
        );

        let pid: u32 = read_file(&pid_file)
            .expect("grandchild pid file should have been written before timeout")
            .trim()
            .parse()
            .expect("valid grandchild pid");

        let proc_handle =
            match unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) } {
                Ok(handle) => handle,
                Err(err) if err.code() == ERROR_INVALID_PARAMETER.to_hresult() => return,
                Err(err) => panic!("cannot check grandchild: {err}"),
            };
        {
            let wait_res = unsafe { WaitForSingleObject(proc_handle, 2000) };
            if wait_res != WAIT_OBJECT_0 {
                let _ = unsafe { TerminateProcess(proc_handle, 1) };
                let _ = unsafe { CloseHandle(proc_handle) };
                panic!("grandchild process {pid} survived timeout: {wait_res:?}");
            }
            let _ = unsafe { CloseHandle(proc_handle) };
        }
    }

    #[test]
    fn job_disarm_preserves_child_on_normal_exit() {
        let mut cmd = create_command("ping.exe").unwrap();
        cmd.args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut child, mut guard) = spawn(&mut cmd, true).unwrap();
        let job = guard.0.as_ref().unwrap().try_clone().unwrap();
        guard.disarm();
        {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            unsafe {
                QueryInformationJobObject(
                    Some(HANDLE(job.as_raw_handle())),
                    JobObjectExtendedLimitInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    None,
                )
            }
            .unwrap();
            let flags = info.BasicLimitInformation.LimitFlags;
            assert_eq!(
                flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT(0)
            );
            assert_eq!(
                flags & JOB_OBJECT_LIMIT_BREAKAWAY_OK,
                JOB_OBJECT_LIMIT_BREAKAWAY_OK
            );
            assert_eq!((flags & JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK).0, 0);
        }

        drop(job);
        drop(guard);

        let still_running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            still_running,
            "disarmed guard should not kill child on drop"
        );
    }
}
