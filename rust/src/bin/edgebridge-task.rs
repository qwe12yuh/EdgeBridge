// SPDX-License-Identifier: MIT

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    std::process::exit(windows::run()?);
}

#[cfg(not(windows))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "EdgeBridge scheduled task launcher requires Windows",
    ))
}

#[cfg(windows)]
mod windows {
    use std::ffi::OsStr;
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::ptr;

    use serde::Deserialize;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcess};

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Config {
        executable: PathBuf,
        working_directory: PathBuf,
        log: PathBuf,
        arguments: Vec<String>,
    }

    pub fn run() -> io::Result<i32> {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let [config] = args.as_slice() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected CONFIG.json",
            ));
        };
        let bytes = fs::read(config)?;
        let config: Config =
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))?;
        if [&config.executable, &config.working_directory, &config.log]
            .iter()
            .any(|path| !path.is_absolute())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected absolute Windows paths",
            ));
        }
        let append = |path: &OsStr| OpenOptions::new().create(true).append(true).open(path);
        let mut error_path = config.log.as_os_str().to_owned();
        error_path.push(".err");
        let mut stderr = append(&error_path)?;
        let result = (|| {
            let stdout = append(config.log.as_os_str())?;
            supervise_current_process()?;
            Command::new(config.executable)
                .current_dir(config.working_directory)
                .args(config.arguments)
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(stdout)
                .stderr(stderr.try_clone()?)
                .status()
        })();
        match result {
            Ok(status) => Ok(status.code().unwrap_or(1)),
            Err(error) => {
                let _ = writeln!(stderr, "Could not run scheduled task: {error}");
                Err(error)
            }
        }
    }

    fn supervise_current_process() -> io::Result<()> {
        // An unnamed, non-inheritable handle is owned by this launcher alone.
        let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // Join before spawning so the child and any native helper inherit the job.
        let assigned = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) != 0
                && AssignProcessToJobObject(job, GetCurrentProcess()) != 0
        };
        if !assigned {
            let error = io::Error::last_os_error();
            unsafe { CloseHandle(job) };
            return Err(error);
        }
        // Windows closes the handle on launcher exit, including a scheduled task stop.
        Ok(())
    }
}
