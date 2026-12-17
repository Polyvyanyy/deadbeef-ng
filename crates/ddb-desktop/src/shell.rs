//! Local action configuration. Commands are arguments, not shell expressions.
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

#[derive(Clone, Debug)]
pub enum Argument {
    Literal(OsString),
    SelectedFiles,
}

#[derive(Clone, Debug)]
pub struct LocalAction {
    executable: PathBuf,
    arguments: Vec<Argument>,
}

impl LocalAction {
    /// Construct only from a user-confirmed local preference, never an imported layout or an IPC message.
    pub fn new(executable: PathBuf, arguments: Vec<Argument>) -> io::Result<Self> {
        if !executable.is_absolute() || !executable.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "action requires an absolute executable path",
            ));
        }
        Ok(Self {
            executable,
            arguments,
        })
    }

    fn invocation(&self, paths: &[&Path]) -> io::Result<Command> {
        let mut command = Command::new(&self.executable);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for arg in &self.arguments {
            match arg {
                Argument::Literal(arg) => {
                    command.arg(arg);
                }
                Argument::SelectedFiles => {
                    for path in paths {
                        if !path.is_absolute() || !path.is_file() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "select only existing local files",
                            ));
                        }
                        command.arg(path);
                    }
                }
            }
        }
        Ok(command)
    }

    pub fn start(&self, paths: &[&Path]) -> io::Result<Child> {
        self.invocation(paths)?.spawn()
    }
}

use ddb_core::tf::{Context, Program};
use ddb_plugin_api::Track;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selection {
    PerFile,
    List,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellAction {
    pub id: String,
    pub label: String,
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub selection: Selection,
    pub reload_metadata: bool,
}

fn files_template(arg: &str) -> bool {
    matches!(arg, "{files}" | "%files%")
}

impl ShellAction {
    pub fn validate(&self) -> io::Result<()> {
        let label = self.label.trim();
        if self.id.is_empty()
            || self.id.len() > 80
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || label.is_empty()
            || label.len() > 160
            || label.chars().any(char::is_control)
            || !self.executable.is_absolute()
            || self.executable.to_str().is_none()
            || self.arguments.len() > 64
            || self
                .arguments
                .iter()
                .any(|arg| arg.len() > 2048 || arg.contains('\0'))
        {
            return Err(io::Error::other(
                "Invalid shell action; use an absolute executable and bounded arguments",
            ));
        }
        for argument in &self.arguments {
            if files_template(argument) {
                continue;
            }
            Program::compile(argument)?;
        }
        Ok(())
    }

    fn expand_one(
        &self,
        track: &Track,
        path: &Path,
        allow_list: bool,
    ) -> io::Result<Vec<Argument>> {
        let mut local = track.clone();
        local.key.uri = path
            .to_str()
            .ok_or_else(|| io::Error::other("The track path is not UTF-8"))?
            .to_owned();
        self.arguments
            .iter()
            .map(|arg| {
                if files_template(arg) {
                    return if allow_list {
                        Ok(Argument::SelectedFiles)
                    } else {
                        Ok(Argument::Literal(path.as_os_str().to_owned()))
                    };
                }
                let value = Program::compile(arg)?
                    .render(&Context {
                        track: Some(&local),
                        suppress_dynamic: true,
                        ..Context::default()
                    })?
                    .text;
                if value.contains('\0') {
                    return Err(io::Error::other("An expanded argument contains NUL"));
                }
                Ok(Argument::Literal(value.into()))
            })
            .collect()
    }

    pub fn run(
        &self,
        tracks: &[(&Track, &Path)],
        cancel: &AtomicBool,
        mut observe: impl FnMut(usize, usize),
    ) -> io::Result<()> {
        self.validate()?;
        let executable = self.executable.canonicalize()?;
        // Refuse interpreters and launchers as the direct action executable.
        // Users can select a trusted executable script, whose code is fixed,
        // and receive these separately expanded parameters as data.
        let name = executable
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if [
            "sh", "bash", "dash", "zsh", "fish", "ksh", "csh", "tcsh", "env", "busybox", "xargs",
            "awk", "gawk", "mawk", "node", "nodejs", "perl", "ruby", "lua", "sed",
        ]
        .contains(&name)
            || name.starts_with("python")
        {
            return Err(io::Error::other(
                "Select a trusted executable script or program instead of a command interpreter",
            ));
        }
        let Some((first, first_path)) = tracks.first().copied() else {
            return Err(io::Error::other("Select at least one local file"));
        };
        if tracks.len() > 256
            || tracks
                .iter()
                .any(|(_, path)| !path.is_absolute() || !path.is_file())
        {
            return Err(io::Error::other("Select 1–256 existing local files"));
        }

        let invoke = |args, paths: &[&Path]| {
            if cancel.load(Ordering::Acquire) {
                return Err(cancelled());
            }
            let mut child = LocalAction::new(executable.clone(), args)?.start(paths)?;
            loop {
                if cancel.load(Ordering::Acquire) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(cancelled());
                }
                if let Some(status) = child.try_wait()? {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(io::Error::other(format!("The action exited with {status}")))
                    };
                }
                std::thread::sleep(Duration::from_millis(35));
            }
        };

        match self.selection {
            Selection::PerFile => {
                let commands = tracks
                    .iter()
                    .map(|(track, path)| self.expand_one(track, path, false))
                    .collect::<io::Result<Vec<_>>>()?;
                for (index, arguments) in commands.into_iter().enumerate() {
                    observe(index, tracks.len());
                    invoke(arguments, &[])?;
                }
                observe(tracks.len(), tracks.len());
            }
            Selection::List => {
                let paths = tracks.iter().map(|(_, path)| *path).collect::<Vec<_>>();
                let mut arguments = self.expand_one(first, first_path, true)?;
                if !arguments
                    .iter()
                    .any(|arg| matches!(arg, Argument::SelectedFiles))
                {
                    arguments.push(Argument::SelectedFiles);
                }
                observe(0, 1);
                invoke(arguments, &paths)?;
                observe(1, 1);
            }
        }
        Ok(())
    }
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Shell action cancelled")
}
