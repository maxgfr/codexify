use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

pub fn find(name: &str) -> Option<std::path::PathBuf> {
    if name.contains(std::path::MAIN_SEPARATOR) {
        let path = std::path::PathBuf::from(name);
        return is_executable(&path).then_some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|entry| entry.join(name))
        .find(|candidate| is_executable(candidate))
        .and_then(|candidate| std::path::absolute(candidate).ok())
}

pub fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    true
}

pub fn is_codexify_binary(program: &str) -> bool {
    let path = Path::new(program);
    path.is_absolute()
        && (path
            .file_name()
            .is_some_and(|name| name == "codexify" || name == "codexify.exe")
            || std::env::current_exe().is_ok_and(|exe| exe == path))
}

pub fn run_status(program: &Path, args: &[OsString]) -> Result<ExitStatus> {
    Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("failed to launch {}", program.display()))
}

pub fn run_checked(program: &Path, args: &[&str], cwd: Option<&Path>) -> Result<()> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    // Backup transports may be called from a JSON hook. Keep their progress
    // output out of stdout, and do not echo potentially credential-bearing URLs.
    let result = command
        .output()
        .with_context(|| format!("failed to launch {}", program.display()))?;
    if !result.status.success() {
        bail!(
            "{} {} exited with {}",
            program.display(),
            args.first().copied().unwrap_or_default(),
            exit_code(result.status)
        );
    }
    Ok(())
}

pub fn output(program: &Path, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let result = command
        .output()
        .with_context(|| format!("failed to launch {}", program.display()))?;
    if !result.status.success() {
        bail!(
            "{} {} exited with {}",
            program.display(),
            args.first().copied().unwrap_or_default(),
            exit_code(result.status)
        );
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
}

pub fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    128
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn signal_exit_code_uses_shell_convention() {
        let status = std::process::Command::new("sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .unwrap();
        assert_eq!(super::exit_code(status), 143);
    }
}
