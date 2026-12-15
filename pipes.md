# Why a Starship prompt can hang after a command exits

**A process can exit while its output pipe stays open.** A pipe reader sees end of file (EOF) only after it consumes the buffered bytes and every copy of the write end closes. A sleeping or suspended process can keep a pipe open without writing a single byte.

This guide describes `wip/windows-job-object-timeout` with [process_control 5.2.0](vscode://file/C:/src/starship/Cargo.lock:2748). The VS Code links target this Windows checkout and its local Cargo cache. The Linux and macOS source links open the Unix implementation in that same cache.

## Two places the prompt can wait

Read the arrows below as the direction bytes travel. Each label represents a set of pipes. Stdout and stderr have separate pipes when both are captured.

```text
Shell                  Starship                 Python 1 → Python 2 → CMake
  │                       │                         │          │         │
  │◄── A: prompt output ──┤◄── B: command output ───┘          │         │
  │                       │          ▲                         │         │
  │                       │          └── copies of B writers ──┴─────────┘
  │                       │
  │ waits for prompt      │ waits for command status and captured output
```

The **shell** starts Starship. **Starship** starts Python 1. Each Python can pass its output handles to the next process. Starship's stdin, stdout and stderr belong to a different generation from the streams it creates for Python.

| Symptom | Who is waiting? | Where to look |
| --- | --- | --- |
| Starship has exited, but the shell is still reading prompt output | Shell, on A | A descendant may have an extra copy of a shell-facing writer. |
| Starship is alive, the direct command exited, and a descendant remains | Starship, on B | Check the output reader and the descendant's stdout **and** stderr. |
| Prompt returns on timeout, but a helper remains alive | Nobody necessarily | Check process-tree cleanup. The helper may have closed all captured streams. |

These are diagnostic clues. A process tree alone cannot tell you which process owns a pipe handle.

### A. The shell captures Starship

[PowerShell](vscode://file/C:/src/starship/src/init/starship.ps1:59) reads stdout and stderr asynchronously and waits for both. [Clink's Lua integration](vscode://file/C:/src/starship/src/init/starship.lua:35) reads stdout through `io.popen(...):read("*a")`. [Bash](vscode://file/C:/src/starship/src/init/starship.bash:78) and [Zsh](vscode://file/C:/src/starship/src/init/starship.zsh:100) capture stdout through command substitution. A shell that only captures stdout need not wait for EOF on stderr.

On Windows, [Starship startup](vscode://file/C:/src/starship/src/main.rs:216) [clears HANDLE_FLAG_INHERIT](vscode://file/C:/src/starship/src/utils/process.rs:14) on its own standard handles. That prevents accidental inheritance of those original handles during ordinary child creation. It does not reach into Python and change what Python passes to CMake.

The [PowerShell integration](vscode://file/C:/src/starship/src/init/starship.ps1:70) on this branch allows up to one second for both streams on A to finish draining **after Starship exits**. That timer cannot start while Starship is blocked on B.

### B. Starship captures a command

[create_command](vscode://file/C:/src/starship/src/utils/mod.rs:244) deliberately gives the command new stdout and stderr writers. Starship keeps the read ends. [Context commands](vscode://file/C:/src/starship/src/context/mod.rs:473) and [Git](vscode://file/C:/src/starship/src/context/git_repo.rs:138) use [exec_timeout](vscode://file/C:/src/starship/src/utils/mod.rs:761). [Custom modules](vscode://file/C:/src/starship/src/modules/custom.rs:193) and [Rust toolchain detection](vscode://file/C:/src/starship/src/modules/rust.rs:409) build their own waits with the same dependency.

**Start debugging at [the reader join](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/control/mod.rs:93).** Follow these steps in order.

1. [Start a reader thread](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/control/mod.rs:87) to drain both streams while the command runs. Waiting for exit before reading could deadlock a command that fills a pipe.
2. [Wait for the direct child](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/control/mod.rs:43) with the configured time limit.
3. If the child exits in time, [join the reader](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/control/mod.rs:90). Joining means waiting for the thread to finish. There is no remaining deadline on this wait. An exit status of zero **or** a nonzero status takes this path.
4. If the direct wait times out, there is no exit status, so the join is skipped. [The timeout handler](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/control/mod.rs:196) attempts to kill and reap the direct child. The reader can continue in the background while another writer survives.

Here is the gap with a 500 ms command timeout.

```text
   0 ms  Starship starts Python and begins collecting output.
  40 ms  Python launches a helper that inherits only stderr.
  50 ms  Python exits with status 0. Starship has all of stdout.
 500 ms  The reader is still waiting for stderr. No timeout fires here.
  60 s   The helper exits. The reader sees EOF and the join returns.
```

If the helper never closes stderr, this wait has no upper bound. Increasing `command_timeout` cannot fix it. [Custom commands using stdin](vscode://file/C:/src/starship/src/modules/custom.rs:207) also write their script before starting the timed wait. A blocked stdin write is a separate way to exceed the configured duration. `ignore_timeout = true` deliberately skips the time limit.

## How the platforms differ

| Platform | How a descendant holds B open | Where the reader waits |
| --- | --- | --- |
| Windows | A launcher passes an inheritable write handle or a duplicate as a standard stream. A suspended process can already own it. | [Windows read2](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/windows/read.rs:255) waits for overlapped I/O events with `WaitForMultipleObjects(..., INFINITE)`. The [process wait](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/windows/mod.rs:237) is separate. |
| Linux | A child can inherit file descriptors across fork and keep them across exec. Descriptors 1 and 2 normally survive exec when used for output. | [Unix read2](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/unix/read.rs:107) calls `poll(..., -1)`. See [Linux pipe(7)](https://man7.org/linux/man-pages/man7/pipe.7.html). |
| macOS | A spawned program can receive the same stdout and stderr descriptors. Moving it into a different process group or session leaves those descriptors open. | [The same Unix reader](vscode://file/C:/Users/jboelter/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/process_control-5.2.0/src/unix/read.rs:82) waits for both streams. See [Apple read(2)](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/read.2.html). |

On Unix, close-on-exec protects descriptors marked for closure. A launcher must still deliberately redirect or close standard streams when a background helper should outlive the capture. Linux and macOS use [ordinary spawning](vscode://file/C:/src/starship/src/utils/process.rs:53) here. Starship does not terminate a Unix process group on this path.

## What Windows jobs change

The current branch requires **both** the [Cargo feature](vscode://file/C:/src/starship/Cargo.toml:37) and the [root TOML option](vscode://file/C:/src/starship/src/configs/starship_root.rs:166). Build on Windows with Rust 1.100 or newer and `cargo build --features windows-job-objects`. Put this before any tables in `starship.toml`:

```toml
windows_job_objects = true
```

[The launcher](vscode://file/C:/src/starship/src/utils/process/job.rs:31) creates a job, starts the direct child suspended, assigns it to the job, then resumes its primary thread. This prevents a fast launcher from spawning descendants before assignment. If creation or assignment fails, Starship logs a debug message and falls back to direct-child handling. There is still a short interval between creation and assignment if Starship itself is forcibly killed.

| Windows behavior | Consequence for the Python → Python → CMake chain |
| --- | --- |
| `DETACHED_PROCESS` | Detaches from the console. CMake can still belong to the job and own pipe writers. |
| `CREATE_SUSPENDED` | The primary thread has not begun executing. CMake can still own inherited handles and be terminated with the job. |
| `CREATE_BREAKAWAY_FROM_JOB` | [Starship permits explicit breakaway](vscode://file/C:/src/starship/src/utils/process/job.rs:78). A process that successfully leaves Starship's job survives its closure. Outer job restrictions can also apply. |

See Microsoft's [process creation flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags) and [job objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects).

**When Python 1 times out**, Starship drops the armed guard. Closing the last job handle terminates remaining members, including a suspended CMake that stayed in the job. This handles the race where a launcher dies before it can resume CMake.

**When Python 1 exits promptly**, Starship [disarms the guard](vscode://file/C:/src/starship/src/utils/mod.rs:779) only after the output wait returns. [Disarming](vscode://file/C:/src/starship/src/utils/process/job.rs:21) lets background helpers survive. If CMake keeps B open, execution stalls before disarming or dropping the guard. Even a correctly assigned job cannot supply the missing deadline.

## Reproduce and isolate the wait

On Linux or macOS, use a temporary Starship configuration with this custom module. Run `starship module custom.pipe_probe` with `STARSHIP_CONFIG` pointing to that file. These are suggested Unix checks, not measured results.

```toml
command_timeout = 500

[custom.pipe_probe]
when = true
shell = ["sh", "-c"]
use_stdin = false
command = 'sleep 3 & echo ready'
```

The shell can exit immediately after printing `ready`. The background sleep holds the writers for roughly three seconds. Compare these replacements for `command`:

| Shell command | Expected observation |
| --- | --- |
| `sleep 3 >/dev/null & echo ready` | Stderr alone can delay the prompt. |
| `sleep 3 >/dev/null 2>&1 & echo ready` | Both writers are redirected. The prompt can return while sleep continues. |
| `sleep 3` | The direct command stays alive. The normal timeout path can run. |

The Windows investigation used two Python launchers and CMake. With jobs enabled, a timed-out launcher lost its suspended CMake descendant. Explicit breakaway survived. When Python exited normally with extra writers inherited, the harness was still waiting at four seconds. Closing extra handles and redirecting the helper's streams allowed prompt completion. Inspect the [suspended and breakaway fixture](vscode://file/C:/src/starship/src/utils/process/job.rs:150) and the [direct timeout regression test](vscode://file/C:/src/starship/src/utils/process/job.rs:246). Neither test bounds the successful-exit reader join.

## What a complete fix must decide

Use one deadline for the direct wait and output collection. Continue draining stdout and stderr concurrently. When time expires, stop outstanding reads and release their resources. Simply abandoning a reader thread can leave it running indefinitely.

Decide separately what to return when the command has exited but the captured bytes are incomplete, and whether to preserve its surviving helpers. Reporting this case as an ordinary timeout would leave the Windows guard armed and could kill a background helper after a successful command. Test that policy explicitly on all three platforms.
