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
