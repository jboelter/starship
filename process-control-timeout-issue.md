# `controlled_with_output().wait()` can block past `time_limit` when a descendant inherits stdout or stderr

A command can exit successfully within its time limit and still leave the caller waiting indefinitely for output. We encountered this while investigating Starship prompt hangs. A standalone Rust reproduction below shows that a silent helper holding **either stdout or stderr** open is enough.

## Where the prompt waits

On [Starship main at 735dc45d](https://github.com/starship/starship/tree/735dc45d8c8734e2638c3fe9646a16191f09c67e), there are two sets of pipes. Arrows show the direction bytes travel. Each capture can have separate stdout and stderr pipes.

```text
Shell                  Starship                 Direct child ──spawns──► Helper
  │                       │                          │                     │
  │◄── A: prompt output ──┤◄── B: command output ────┘                     │
  │                       │          ▲                                     │
  │                       │          └──── inherited copy of a B writer ───┘
  │                       │
  │ waits for prompt      │ waits for child status and captured output
```

- **A.** [PowerShell](https://github.com/starship/starship/blob/735dc45d8c8734e2638c3fe9646a16191f09c67e/src/init/starship.ps1#L59-L61) waits for both of Starship's output streams to finish. An extra writer can keep the shell waiting even after Starship exits.
- **B.** [Starship's custom module](https://github.com/starship/starship/blob/735dc45d8c8734e2638c3fe9646a16191f09c67e/src/modules/custom.rs#L179-L215) captures its own command's output with `process_control`. Here Starship itself is still running, blocked inside `.wait()`. **This report concerns B.**

The same four processes from the diagram above appear here in the stderr-only case. Time runs downward. The bars show the shell's wait and the lifetimes of Starship, the direct child, and the helper. The reader runs inside Starship. Timings illustrate the 500 ms example.

```mermaid
sequenceDiagram
    participant S as Shell
    participant T as Starship
    participant P as Direct child
    participant H as Helper
    S->>T: Launch with prompt output pipe A
    activate S
    activate T
    T->>P: Spawn with stdout and stderr writers for B
    activate P
    T->>T: Start reader thread for both streams
    P->>H: Pass a copy of the B stderr writer
    activate H
    Note over H: stdout goes to null
    P->>T: Write ready to stdout
    P-->>T: Exit 0 and close both writers
    deactivate P
    Note over T,H: B has no stdout writers and one stderr writer
    T->>T: Join reader thread after child exit
    rect rgb(255, 241, 205)
        Note over S,H: 500 ms deadline passes while the helper sleeps
        Note over S,T: Shell waits on A. Starship's reader waits for stderr EOF on B.
    end
    H-->>T: Exit after 3 s closes the last stderr writer
    deactivate H
    T->>T: Reader sees EOF and wait() returns success
    T-->>S: Return prompt on A and exit
    deactivate T
    deactivate S
```

## Short Starship reproduction (Linux or macOS)

Save this as `pipe-probe.toml` in a temporary directory. Run the module directly to isolate B from the shell's prompt integration.

```toml
command_timeout = 500

[custom.pipe_probe]
when = true
shell = ["sh", "-c"]
use_stdin = false
command = 'sleep 3 & echo ready'
```

```sh
time env STARSHIP_CONFIG="$PWD/pipe-probe.toml" starship module custom.pipe_probe
```

The shell prints `ready` and exits while the background sleep keeps both writers open. Try replacing just the `command` value. These are expected Unix outcomes, not measured timings.

| Command | Expected behavior |
| --- | --- |
| `sleep 3 & echo ready` | Both writers stay open for about three seconds. |
| `sleep 3 >/dev/null & echo ready` | Stderr alone delays completion. |
| `sleep 3 2>/dev/null & echo ready` | Stdout alone delays completion. |
| `sleep 3 >/dev/null 2>&1 & echo ready` | The module can return immediately while sleep continues. |
| `sleep 3` | The direct command stays alive long enough to trigger the 500 ms timeout. |

## Short Starship reproduction (Windows PowerShell)

Save this as `pipe-probe.toml`. The two-second limit gives Windows PowerShell time to start. The direct shell launches a silent helper, prints `ready`, and exits without waiting for the helper.

```toml
command_timeout = 2000

[custom.pipe_probe]
when = true
shell = ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command"]
use_stdin = false
command = 'Start-Process powershell.exe -NoNewWindow -ArgumentList "-NoProfile -NonInteractive -Command Start-Sleep 3"; echo ready'
```

Run this in PowerShell from the directory containing the file.

```powershell
$previous = $env:STARSHIP_CONFIG
try {
    $env:STARSHIP_CONFIG = (Resolve-Path ./pipe-probe.toml).Path
    Measure-Command { starship module custom.pipe_probe | Out-Host }
} finally {
    $env:STARSHIP_CONFIG = $previous
}
```

For a comparison, replace `-NoNewWindow` with `-WindowStyle Hidden` and run it again. Both variants start the same three-second helper. On a Windows debug build of Starship main (`735dc45d`), both printed `ready` without a timeout warning.

| Helper launch option | Elapsed time for the whole Starship invocation |
| --- | ---: |
| `-NoNewWindow` | 5.08 s |
| `-WindowStyle Hidden` | 1.00 s |

Changing how PowerShell launches the helper changes more than its standard streams. The Rust example below isolates stdout and stderr individually.

## Measured behavior with process_control alone (Windows)

I set a **500 ms** time limit. The direct child starts a silent three-second helper, prints `ready`, and exits immediately. The helper either inherits each stream or redirects it to null.

| Streams inherited by helper | Time spent in `.wait()` | Result |
| --- | ---: | --- |
| Neither | 21 ms | Success |
| stdout only | 3.022 s | Success |
| stderr only | 3.034 s | Success |
| Both | 3.032 s | Success |

## Why a silent helper can block the caller

**A process can exit while its output pipe stays open.** The reader sees end of file (EOF) only after it consumes the buffered bytes and every copy of the pipe's write end closes.

1. **The direct child exits.** The caller has the exit status, all of stdout, and EOF on stdout. The helper still holds a copy of the stderr writer, even though it never writes a byte.
2. **The 500 ms deadline passes.** The timed process wait already finished. The caller is now waiting for the output reader thread to finish, and that wait has no deadline.
3. **The helper exits after three seconds.** Its copy of the stderr writer closes. The reader finally sees EOF and `.wait()` returns success.

The same sequence applies with stdout and stderr reversed. If the helper keeps either writer open indefinitely, the caller can wait indefinitely too.

## Expected behavior

I'd like a way to bound the entire wait, including output collection. With a 500 ms budget, the caller should be able to regain control near that deadline and tell whether the child exited but output collection was incomplete.

The [`time_limit` docs](https://docs.rs/process_control/5.2.0/process_control/trait.Control.html#tymethod.time_limit) describe a limit on the process. If that scope is intentional, could we document the unbounded drain and provide a separate output deadline or cancellation option?

## Standalone Rust reproduction

Tested on Windows ARM64 (`aarch64-pc-windows-msvc`), Rust 1.100.1, `process_control` 5.2.0. Run `cargo new --edition 2021 pipe-repro`, add `process_control = "=5.2.0"` under `[dependencies]`, replace `src/main.rs` with the code below, and run `cargo run` inside the project.

The Windows setup clears the inherit flag on the original pipe handles before spawning the helper. Without that step, even the redirected control took three seconds on this machine.

```rust
use process_control::{ChildExt, Control};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn main() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    match std::env::args().nth(1).as_deref() {
        Some("helper") => std::thread::sleep(Duration::from_secs(3)),
        Some(mode) => {
            // Prevent Windows from copying the original pipe handles as well.
            #[cfg(windows)]
            {
                use std::os::windows::io::{AsRawHandle, RawHandle};
                #[link(name = "kernel32")]
                extern "system" {
                    fn SetHandleInformation(h: RawHandle, mask: u32, flags: u32) -> i32;
                }
                for h in [
                    std::io::stdout().as_raw_handle(),
                    std::io::stderr().as_raw_handle(),
                ] {
                    assert_ne!(unsafe { SetHandleInformation(h, 1, 0) }, 0);
                }
            }
            // The direct child exits without waiting for the helper.
            let _helper = Command::new(exe)
                .arg("helper")
                .stdin(Stdio::null())
                .stdout(if matches!(mode, "stdout" | "both") {
                    Stdio::inherit()
                } else {
                    Stdio::null()
                })
                .stderr(if matches!(mode, "stderr" | "both") {
                    Stdio::inherit()
                } else {
                    Stdio::null()
                })
                .spawn()?;
            println!("ready");
        }
        None => {
            for mode in ["neither", "stdout", "stderr", "both"] {
                let child = Command::new(&exe)
                    .arg(mode)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                let start = Instant::now();
                let result = child
                    .controlled_with_output()
                    .time_limit(Duration::from_millis(500))
                    .terminate_for_timeout()
                    .wait()?;
                println!(
                    "{mode}: {:?}, success = {}",
                    start.elapsed(),
                    result.is_some_and(|out| out.status.success())
                );
            }
        }
    }
    Ok(())
}
```

## Where the wait occurs

In [the 5.2.0 output path](https://github.com/dylni/process_control/blob/59041d9d47477a09cfb36e20c74ef5241837e526/src/control/mod.rs#L84-L102), the direct child returns an exit status, then the caller joins the reader thread without a deadline. The reader is still waiting for EOF on one or both streams. The same join is shared across platforms. I only measured Windows.

## Related work

[process_control #34](https://github.com/dylni/process_control/issues/34) requests Windows process-tree termination. In this example the direct child exits **before** the deadline, so timeout-triggered tree termination never runs. A caller may also want the helper to survive.

Three Starship proposals are relevant. None is required for the reproduction.

- [Open PR #7973](https://github.com/starship/starship/pull/7973) would prevent accidental inheritance of the shell-facing handles on A.
- [Open PR #7977](https://github.com/starship/starship/pull/7977) would bound PowerShell's wait on A after Starship exits. That timer cannot start while Starship is blocked on B.
- [Draft PR #7975](https://github.com/starship/starship/pull/7975) would use Windows Job Objects for process-tree cleanup. The caller cannot reach that cleanup while waiting for the reader on B.
