//! Own child process family, never a global process-name kill.
use std::{io, process::ExitStatus, time::Duration};

const QUIESCE_TIMEOUT: Duration = Duration::from_secs(5);
use tokio::process::{Child, Command};

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{mem::size_of, os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle}, ptr};
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::{
            Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next},
            JobObjects::{AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT_JOB_MEMORY, JobObjectExtendedLimitInformation, SetInformationJobObject,
                TerminateJobObject, QueryInformationJobObject,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation},
            Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, GetProcessIdOfThread, OpenThread,
                ResumeThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME},
        },
    };

    pub struct Tree(OwnedHandle);
    impl Tree {
        pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Self)> {
            // SAFETY: null name/attributes make a private non-inheritable job.
            let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if raw.is_null() { return Err(io::Error::last_os_error()); }
            // SAFETY: successful CreateJobObjectW transferred a unique handle.
            let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_JOB_MEMORY;
            limits.BasicLimitInformation.ActiveProcessLimit = 12;
            limits.JobMemoryLimit = 1024 * 1024 * 1024;
            // SAFETY: a valid job and initialized C-layout limits buffer.
            if unsafe { SetInformationJobObject(
                job.0.as_raw_handle(), JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) } == 0 { return Err(io::Error::last_os_error()); }

            // Suspend before any user-mode execution: PyInstaller/Node cannot
            // spawn descendants until after assignment to the private job.
            cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
            let mut child = cmd.spawn()?;
            let result = (|| {
                let process = child.raw_handle().ok_or_else(|| io::Error::other("missing child handle"))?;
                let pid = child.id().ok_or_else(|| io::Error::other("missing child id"))?;
                // SAFETY: live child handle borrowed from Child, job owned above.
                if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), process) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                resume_primary_thread(pid)
            })();
            if let Err(error) = result {
                let _ = job.terminate();
                let _ = child.start_kill(); // also covers assignment failure
                return Err(error);
            }
            Ok((child, job))
        }

        pub fn terminate(&self) -> io::Result<()> {
            // SAFETY: private owned job, no foreign processes can be assigned.
            if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
                Err(io::Error::last_os_error())
            } else { Ok(()) }
        }
        fn active_processes(&self) -> io::Result<u32> {
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: private live job, initialized writable C-layout buffer.
            if unsafe { QueryInformationJobObject(
                self.0.as_raw_handle(), JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32, ptr::null_mut(),
            ) } == 0 { return Err(io::Error::last_os_error()); }
            Ok(info.ActiveProcesses)
        }

        async fn quiesce(&self) -> io::Result<()> {
            if self.active_processes()? > 0 { self.terminate()?; }
            let deadline = tokio::time::Instant::now() + QUIESCE_TIMEOUT;
            while self.active_processes()? > 0 {
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "external child job did not quiesce"));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok(())
        }

        pub async fn wait_quiesced(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
            let status = child.wait().await?;
            self.quiesce().await?;
            Ok(status)
        }

        pub async fn abort(&mut self, child: &mut Child) -> io::Result<()> {
            self.quiesce().await?;
            child.wait().await.map(|_| ())
        }
        // Closing the last handle kills any remaining owned descendants,
        // including on future drop, panic unwind, or Engine process exit.
    }

    fn resume_primary_thread(pid: u32) -> io::Result<()> {
        // A newly created suspended process has one primary thread. std's
        // process API does not expose its handle; find it in an OS snapshot
        // and recheck its owner after OpenThread before resuming.
        // SAFETY: documented Toolhelp APIs, initialized records.
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if raw == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()); }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut found = None;
        let mut ok = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        while ok != 0 {
            if entry.th32OwnerProcessID == pid {
                if found.replace(entry.th32ThreadID).is_some() {
                    return Err(io::Error::other("ambiguous suspended child thread"));
                }
            }
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            ok = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        let tid = found.ok_or_else(|| io::Error::other("missing suspended child thread"))?;
        let raw = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
        if raw.is_null() { return Err(io::Error::last_os_error()); }
        let thread = unsafe { OwnedHandle::from_raw_handle(raw) };
        if unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } != pid {
            return Err(io::Error::other("thread owner changed"));
        }
        if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
            return Err(io::Error::other("could not resume suspended child"));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{fs, path::Path};

    // The child leader remains unreaped until its private group has become
    // quiescent. Its PID cannot be reused while it is a zombie.
    pub struct Tree(Option<i32>);
    impl Tree {
        pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Self)> {
            // SAFETY: setsid is async-signal-safe and creates a new session
            // and process group before exec. The child cannot share a session
            // with another server job or an unrelated caller's process.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
                });
            }
            // The Linux guard alone owns signaling. Tokio must not issue a
            // separate PID-based kill after a possibly externally reaped child.
            cmd.kill_on_drop(false);
            let child = cmd.spawn()?;
            let Some(pid) = child.id().and_then(|n| i32::try_from(n).ok()).filter(|n| *n > 1) else {
                return Err(io::Error::other("missing private process group"));
            };
            Ok((child, Self(Some(pid))))
        }

        // waitid with WNOWAIT observes ownership and exit without reaping.
        // On ECHILD never signal the numeric PID/group again.
        fn observe(&mut self) -> io::Result<bool> {
            let pid = self.0.ok_or_else(|| io::Error::other("child group ownership ended"))?;
            loop {
                // SAFETY: siginfo_t is C memory written by waitid.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let ret = unsafe {
                    libc::waitid(libc::P_PID, pid as libc::id_t, &mut info,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
                };
                if ret == 0 {
                    // Linux with WNOHANG leaves si_pid zero if no exit yet.
                    let observed = unsafe { info.si_pid() };
                    if observed == 0 || observed == pid { return Ok(observed == pid); }
                    self.0 = None;
                    return Err(io::Error::other("child ownership could not be established"));
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) { continue; }
                if err.raw_os_error() == Some(libc::ECHILD) { self.0 = None; }
                return Err(err);
            }
        }

        fn signal(&mut self) -> io::Result<()> {
            let pid = match self.0 { Some(pid) => pid, None => return Ok(()) };
            self.observe()?;
            // SAFETY: the still-owned child is not reaped. Verify it retains
            // the private session and group before addressing that group.
            if unsafe { libc::getpgid(pid) } != pid || unsafe { libc::getsid(pid) } != pid {
                return Err(io::Error::other("child no longer owns its private group"));
            }
            if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) { return Err(err); }
            }
            Ok(())
        }

        async fn quiesce(&mut self) -> io::Result<()> {
            let pid = self.0.ok_or_else(|| io::Error::other("child group ownership ended"))?;
            let deadline = tokio::time::Instant::now() + QUIESCE_TIMEOUT;
            loop {
                self.signal()?;
                // Only an exited, unreaped leader pins the PGID reliably;
                // do not reap until all live members have gone. The private
                // session check also detects an unexpected new process group.
                if self.observe()? && !session_has_live_members(pid)? {
                    self.0 = None;
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "external child group did not quiesce"));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        pub async fn wait_quiesced(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
            while !self.observe()? {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            // Main exited successfully or unsuccessfully; stop any residual
            // descendants even if they closed stdout/stderr. Do not reap yet.
            self.quiesce().await?;
            child.wait().await
        }

        pub async fn abort(&mut self, child: &mut Child) -> io::Result<()> {
            if self.0.is_some() {
                self.quiesce().await?;
            }
            // Either fully quiesced, or ownership was lost and the OS wait
            // fails; never send a signal using a relinquished numeric ID.
            child.wait().await.map(|_| ())
        }
    }
    impl Drop for Tree {
        fn drop(&mut self) {
            // Future drop/panic cannot await. Best effort only, before Child
            // is dropped/reaped. No artifact can be validated on this path.
            let _ = self.signal();
        }
    }

    struct ProcStat { pid: i32, ppid: i32, group: i32, session: i32, state: u8, threads: u32 }
    fn proc_stat(path: &Path) -> io::Result<Option<ProcStat>> {
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
            Err(error) => return Err(error),
        };
        // comm can contain spaces, ')' and non-UTF8. Only parse numeric
        // process metadata after the final ')' delimiter; never retain names.
        let invalid = || io::Error::other("invalid proc process accounting");
        let open = data.iter().position(|b| *b == b'(').ok_or_else(invalid)?;
        let close = data.iter().rposition(|b| *b == b')').filter(|n| *n > open).ok_or_else(invalid)?;
        let pid = std::str::from_utf8(&data[..open]).map_err(|_| invalid())?.trim().parse::<i32>().map_err(|_| invalid())?;
        let text = std::str::from_utf8(&data[close + 1..]).map_err(|_| invalid())?;
        let fields: Vec<_> = text.split_ascii_whitespace().collect();
        if fields.len() < 18 || fields[0].len() != 1 { return Err(invalid()); }
        let numeric = |index: usize| fields[index].parse::<i32>().map_err(|_| invalid());
        Ok(Some(ProcStat {
            pid, state: fields[0].as_bytes()[0], ppid: numeric(1)?,
            group: numeric(2)?, session: numeric(3)?,
            threads: fields[17].parse::<u32>().map_err(|_| invalid())?,
        }))
    }

    fn session_has_live_members(leader: i32) -> io::Result<bool> {
        // Require /proc to refer to our PID namespace and expose the still
        // unreaped direct child. Do not assume a hidden group is empty.
        let me = std::process::id() as i32;
        let self_stat = proc_stat(Path::new("/proc/self/stat"))?.ok_or_else(|| io::Error::other("proc accounting unavailable"))?;
        let leader_path = Path::new("/proc").join(leader.to_string()).join("stat");
        let main = proc_stat(&leader_path)?.ok_or_else(|| io::Error::other("unreaped child missing in proc accounting"))?;
        if self_stat.pid != me || main.pid != leader || main.ppid != me
            || main.group != leader || main.session != leader || main.state != b'Z' || main.threads > 1 {
            return Err(io::Error::other("could not establish private child session identity"));
        }

        let mut count = 0usize;
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()).filter(|n| *n > 0) else { continue; };
            count += 1;
            if count > 65_536 { return Err(io::Error::other("proc accounting limit exceeded")); }
            let Some(info) = proc_stat(&entry.path().join("stat"))? else { continue; };
            if info.pid != pid { return Err(io::Error::other("process accounting changed")); }
            if info.session == leader && (!matches!(info.state, b'Z' | b'X' | b'x') || info.threads > 1) {
                if info.group != leader {
                    // A trusted extractor must not escape its private group.
                    // Do not guess ownership of another numeric PGID.
                    return Err(io::Error::other("external child changed process group"));
                }
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::*;
    pub struct Tree;
    impl Tree {
        pub fn spawn(_: &mut Command) -> io::Result<(Child, Self)> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "external process quiescence is supported only on Windows and Linux"))
        }
        pub async fn wait_quiesced(&mut self, _: &mut Child) -> io::Result<ExitStatus> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "external child not supported"))
        }
        pub async fn abort(&mut self, _: &mut Child) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "external child not supported"))
        }
    }
}

pub use platform::Tree;
