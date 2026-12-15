# Windows job objects and command timeouts

Research notes for the opt-in implementation on `wip/windows-job-object-timeout`.

**When a command times out, Starship can terminate a suspended descendant even if the launcher that created it has already died.** This works when Windows assigned the command to Starship's job and the descendant remained a member. A process that explicitly breaks away can survive by design.

## The failure we investigated

```text
Starship
└── Python 1      Starship waits for this process
    └── Python 2  launches CMake
        └── CMake starts suspended
```

The reported timeout hit Python 1 while CMake was suspended. Terminating Python 1 alone leaves Windows free to keep Python 2 and CMake alive. If the code responsible for resuming CMake never runs, CMake can remain suspended indefinitely. It can hold a pipe open without executing a single instruction.

We reproduced the suspended state deliberately. We did not capture the original launch flags or establish which process held the original pipe. In particular, **detaching from a console and leaving a job are independent operations**.

| Windows creation flag | Effect on this chain |
| --- | --- |
| `CREATE_SUSPENDED` | The primary thread waits for someone to resume it. Windows can still terminate the process. |
| `DETACHED_PROCESS` | The child does not inherit its parent's console. It can still belong to the job and inherit pipe handles. |
| `CREATE_BREAKAWAY_FROM_JOB` | The launcher requests that the child leave the job. Starship permits this explicitly. Other jobs in the chain can impose their own restrictions. |

See Microsoft's [process creation flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags) and [nested job rules](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs).

## Enable both switches

Build the Windows binary with Rust 1.100 or later. The feature uses `ChildExt::main_thread_handle`, which became stable in 1.100. The default build retains the repository's Rust 1.95 minimum.

```powershell
cargo build --locked --release --features windows-job-objects
```

Put this at the top level of `starship.toml`, before any module tables.

```toml
windows_job_objects = true
```

Use the newly built binary in the shell. The [Cargo feature](Cargo.toml) and [configuration setting](src/configs/starship_root.rs) both default to off. Omitting either switch preserves direct-child timeout behavior. Setting the TOML value to `false` disables jobs without rebuilding. The setting has no effect outside Windows.

The setting reaches [context commands](src/context/mod.rs), [Git](src/context/git_repo.rs), [custom modules](src/modules/custom.rs), and [Rust toolchain detection](src/modules/rust.rs). The standalone command runner used by bug reporting has no prompt configuration and passes `false`.

## What owns the process tree

The [Windows spawn helper](src/utils/process/job.rs) creates a separate, unnamed job for each command. One module timing out should leave other concurrently running modules alone. Starship owns the non-inheritable job handle. Descendants acquire job membership through Windows process creation, so they do not need a copy of that handle.

1. Set `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and `JOB_OBJECT_LIMIT_BREAKAWAY_OK`. Leave silent breakaway disabled so ordinary descendants remain members.
2. Start the direct child suspended. Assign it to the job before resuming its primary thread. A fast launcher cannot start grandchildren before assignment.
3. Keep the job handle alive while the command runs and Starship collects output.

| Outcome | What the current code does |
| --- | --- |
| Direct child times out | `process_control` tries to kill and reap the direct child. Dropping the guard closes the last job handle, which terminates remaining members, including suspended descendants. |
| Wait returns output, including a nonzero exit status | Clear kill-on-close, preserve explicit breakaway permission, then close the handle. Background helpers can continue. |
| Wait fails or Starship exits while the job is armed | Closing the last handle also terminates members. Cleanup can therefore happen without a timeout. |
| Job creation or assignment fails | Log at debug level and fall back to direct-child handling. After failed assignment, resume the suspended child before returning. No tree cleanup is guaranteed. |
| Resuming the primary thread fails | Attempt to kill and reap the direct child and return the error. |
| Clearing kill-on-close fails | Warn and close the handle. Remaining members can die even after a successful command. |

Windows documents the [job lifetime and termination rules](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects). For a surviving process, first check debug logs for job setup failures, then check whether a launcher requested breakaway. A detached console alone does not explain survival.

## Two different startup races

**The command starts a helper before assignment.** Spawning a running Python and then assigning it to the job leaves a gap. Windows does not retroactively collect its existing descendants. Suspending Python 1 before assignment closes this gap. Once assigned, its ordinary descendants join the job even if they start suspended themselves.

**Starship dies before assignment.** The current sequence still has a smaller window.

```text
Create suspended Python 1  →  AssignProcessToJobObject  →  ResumeThread
                          ↑
              If Starship dies here, the job is empty.
```

An external termination or crash in that window can leave Python 1 suspended. Starship's own command timeout starts later. On Windows 10 and newer, [PROC_THREAD_ATTRIBUTE_JOB_LIST](https://devblogs.microsoft.com/oldnewthing/20230209-00/?p=107812) lets Windows assign the job during creation. Rust 1.100 still gates the raw process attribute API behind an unstable feature. Revisit this when stable Rust supports it or if the project adopts a native process creation path.

## What we verified on Windows

The manual experiment used a Starship custom module, Python 3.14 as both launchers, and CMake as the final process. The module timeout was 1,200 ms. The harness opened a process handle while CMake was alive, waited for Starship to return, then checked that same handle and cleaned up intentional survivors.

| Scenario | Observed CMake state |
| --- | --- |
| Feature built, TOML omitted or false, direct child timed out | Survived |
| Both switches enabled, detached and suspended at timeout | Terminated |
| Suspended and assigned to an additional nested job | Terminated |
| Explicit breakaway, running or suspended at timeout | Survived |
| Normal launcher exit with captured handles closed or redirected | Survived |

The targeted suites passed 50 tests with the default build and 56 with the feature. Earlier stress testing passed 32 concurrent rounds of suspended cleanup, breakaway, and normal release. These checks exercised the startup window by holding the leaf suspended. They did not force Starship to crash before assignment or force an outer job to reject nesting.

To repeat the local job tests without the Python or CMake dependencies, run the following from the repository root. The test binary acts as the launchers. These filters avoid the separate PowerShell test with the PID reuse risk described below.

```powershell
cargo test --locked --lib --features windows-job-objects -- suspended_detached_leaf_dies_with_job explicit_breakaway_survives_job job_disarm_preserves_child_on_normal_exit jobs_require_explicit_config_opt_in
```

## Open review items

1. **Fix the PowerShell test's cleanup before merging.** [The timeout test](src/utils/process/job.rs) reopens a PID after the expected termination and can call `TerminateProcess` on a different process if Windows reused the PID. Retain a handle before triggering timeout, or let a bounded helper exit on its own.
2. **Decide what `ignore_timeout = true` promises.** Custom modules currently join the job before the code checks this setting. They have no deadline, but an error or abrupt Starship exit can still kill their helpers. Skip job assignment for these commands if they must outlive Starship.
3. **Preserve future creation flags.** The helper sets `creation_flags(CREATE_SUSPENDED)` and resets the flags to zero. Current production callers supply no flags. If a caller needs other flags, combine them explicitly at the spawn site.

## When the prompt still hangs

The PowerShell workaround bounds the shell's wait after Starship exits. Clearing inheritance on Starship's standard handles prevents accidental copies of the shell's pipe writers. Jobs address surviving processes when a command times out.

There is a separate case we reproduced with the Python chain. If the direct child exits in time but CMake retains a command output writer, `process_control` 5.2.0 can wait indefinitely for the reader thread. Starship never reaches the guard's cleanup path. See [the pipe investigation](pipes.md) for the two sets of handles, the affected shells, and how to isolate that wait.
