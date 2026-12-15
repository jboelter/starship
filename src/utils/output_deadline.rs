use super::*;
use std::thread;

fn helper(mode: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "utils::output_deadline::child", "--nocapture"])
        .env("STARSHIP_TEST_PIPE", mode)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

#[test]
fn child() {
    let Ok(mode) = std::env::var("STARSHIP_TEST_PIPE") else {
        return;
    };
    match mode.as_str() {
        "large" => {
            for _ in 0..64 {
                std::io::stdout().write_all(&[b'x'; 8192]).unwrap();
                std::io::stderr().write_all(&[b'y'; 8192]).unwrap();
            }
        }
        "late" => {
            thread::sleep(Duration::from_millis(100));
            println!("late output");
        }
        "wait" | "write" => {
            let dir = PathBuf::from(std::env::var_os("STARSHIP_TEST_DIR").unwrap());
            fs::write(dir.join("ready"), []).unwrap();
            // Finite fallback even if the parent test fails before releasing us.
            for _ in 0..250 {
                if dir.join("release").exists() {
                    fs::write(dir.join("alive"), []).unwrap();
                    return;
                }
                thread::sleep(Duration::from_millis(20));
                if mode == "write" {
                    let _ = writeln!(std::io::stderr(), "tick");
                }
            }
        }
        _ => {
            let mut cmd = helper(match mode.as_str() {
                "periodic" => "write",
                "short" => "late",
                _ => "wait",
            });
            if mode != "stderr" {
                cmd.stdout(Stdio::inherit());
            } else {
                cmd.stdout(Stdio::null());
            }
            if mode != "stdout" {
                cmd.stderr(Stdio::inherit());
            } else {
                cmd.stderr(Stdio::null());
            }
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(
                &mut cmd,
                windows::Win32::System::Threading::DETACHED_PROCESS.0,
            );
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            drop(cmd.spawn().unwrap());
            println!("done");
        }
    }
}

#[test]
fn inherited_pipes() {
    thread::scope(|scope| {
        for mode in ["stdout", "stderr", "both", "periodic", "wait"] {
            scope.spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let mut cmd = helper(mode);
                cmd.env("STARSHIP_TEST_DIR", dir.path());
                let start = Instant::now();
                let output = capture::wait(
                    cmd.spawn().unwrap(),
                    start,
                    Some(Duration::from_millis(750)),
                )
                .unwrap();
                let elapsed = start.elapsed();
                fs::write(dir.path().join("release"), []).unwrap();
                assert!(dir.path().join("ready").exists(), "{mode}");
                assert!(
                    elapsed >= Duration::from_millis(700) && elapsed < Duration::from_secs(3),
                    "{mode}: {elapsed:?}"
                );
                assert!(output.is_none(), "{mode}");
                if mode != "wait" {
                    while !dir.path().join("alive").exists() {
                        assert!(start.elapsed() < Duration::from_secs(4), "{mode}");
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            });
        }
    });
}

#[test]
fn large_output() {
    let out = exec_timeout(&mut helper("large"), Duration::from_secs(5)).unwrap();
    assert!(out.stdout.contains(&"x".repeat(524288)));
    assert_eq!(out.stderr, "y".repeat(524288));
}

#[test]
fn complete_output_after_child_exit() {
    for limit in [Some(Duration::from_secs(3)), None] {
        let start = Instant::now();
        let child = helper("short").spawn().unwrap();
        let out = capture::wait(child, start, limit).unwrap().unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("done") && text.contains("late output"));
    }
}
