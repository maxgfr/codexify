use crate::command;
use anyhow::Result;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Git as the backup runs it. The snapshot is stored byte for byte, and no
/// setting of the user's own repositories may get in the way: an unattended
/// push cannot answer a passphrase prompt, and their hooks are not about it.
pub(crate) struct Git {
    program: PathBuf,
    work: PathBuf,
    bounded: bool,
    settings: Vec<(&'static str, String)>,
    environment: Vec<(&'static str, OsString)>,
}

impl Git {
    pub(crate) fn new(program: PathBuf, work: PathBuf, bounded: bool) -> Self {
        Self {
            program,
            work,
            bounded,
            settings: Vec::new(),
            environment: Vec::new(),
        }
    }

    pub(crate) fn work(&self) -> &Path {
        &self.work
    }

    /// Add a setting, which outranks every configuration file.
    pub(crate) fn setting(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.settings.push((key, value.into()));
        self
    }

    pub(crate) fn environment(mut self, key: &'static str, value: impl Into<OsString>) -> Self {
        self.environment.push((key, value.into()));
        self
    }

    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        // After whatever the environment already configures this way
        let first: usize = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(0);
        let ours = [
            ("commit.gpgSign", "false"),
            ("push.gpgSign", "false"),
            ("core.hooksPath", "/dev/null"),
            ("core.autocrlf", "false"),
            ("core.safecrlf", "false"),
            // Or the executable bit is not stored, nor given back
            ("core.fileMode", if cfg!(unix) { "true" } else { "false" }),
            ("log.showRoot", "true"),
            ("log.showSignature", "false"),
        ];
        let settings: Vec<_> = ours
            .into_iter()
            .chain(self.settings.iter().map(|(key, value)| (*key, &**value)))
            .collect();
        command.env("GIT_CONFIG_COUNT", (first + settings.len()).to_string());
        for (index, (key, value)) in (first..).zip(settings) {
            command
                .env(format!("GIT_CONFIG_KEY_{index}"), key)
                .env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_PREFIX",
            "GIT_COMMON_DIR",
        ] {
            command.env_remove(variable);
        }
        command.envs(self.environment.iter().map(|(key, value)| (key, value)));
        command.args(args);
        if self.work.is_dir() {
            command.current_dir(&self.work);
        }
        if self.bounded {
            // Git and ssh prompt on /dev/tty, which belongs to Codex by then.
            command.env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
        }
        command
    }

    pub(crate) fn succeeds(&self, args: &[&str]) -> Result<bool> {
        Ok(self.command(args).output()?.status.success())
    }

    pub(crate) fn bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        command::checked_bytes(self.command(args), args)
    }

    pub(crate) fn output(&self, args: &[&str]) -> Result<String> {
        command::checked_output(self.command(args), args)
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<()> {
        self.output(args).map(drop)
    }

    /// For the commands that reach the remote.
    pub(crate) fn transfer(&self, args: &[&str]) -> Result<()> {
        let mut command = self.command(args);
        if self.bounded && std::env::var_os("GIT_SSH").is_none() {
            let ssh = std::env::var("GIT_SSH_COMMAND")
                .or_else(|_| self.output(&["config", "core.sshCommand"]))
                .unwrap_or_else(|_| "ssh".to_owned());
            command.env("GIT_SSH_COMMAND", format!("{ssh} -o BatchMode=yes"));
        }
        command::checked_output(command, args).map(drop)
    }

    pub(crate) fn commit(&self, message: &str) -> Result<()> {
        let args = ["commit", "--quiet", "-m", message];
        let mut command = self.command(&args);
        for (role, name, email) in [
            ("GIT_AUTHOR_IDENT", "GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL"),
            (
                "GIT_COMMITTER_IDENT",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
            ),
        ] {
            if !self.succeeds(&["var", role])? {
                command
                    .env(name, "Codexify")
                    .env(email, "codexify@localhost");
            }
        }
        command::checked_output(command, &args).map(drop)
    }
}
