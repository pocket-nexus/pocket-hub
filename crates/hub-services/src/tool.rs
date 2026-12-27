//! A program Hub runs to its end on Bun: `bun install`, a compiler.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::child::InheritNothing;
use crate::util::{inherited_env, path_with, signal_group, tail};

/// The output kept: its end, where errors are.
const MAX_OUTPUT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub success: bool,
    /// How it ended, as `exit status: 1`.
    pub status: String,
    /// Both streams, standard output first.
    pub text: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("did not finish in {0} s")]
    Timeout(u64),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Runs `bun <args>` in `folder` for at most `limit`, with the environment a
/// child of Hub keeps and none of Hub's descriptors. Past the limit its whole
/// process group is killed: `bun install` runs lifecycle scripts, a compiler
/// other compilers.
pub async fn run_bun<A: AsRef<OsStr>>(bun: &Path, args: impl IntoIterator<Item = A>, folder: &Path, limit: Duration) -> Result<ToolOutput, ToolError> {
    let mut command = tokio::process::Command::new(bun);
    command
        .args(args)
        .current_dir(folder)
        .env_clear()
        .envs(inherited_env())
        .env("PATH", path_with(bun))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .inherit_nothing();
    let child = command.spawn()?;
    // A caller that stops waiting ends the group too.
    let mut group = Group(child.id());
    let output = match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(output) => output?,
        Err(_) => return Err(ToolError::Timeout(limit.as_secs())),
    };
    group.0 = None;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(ToolOutput { success: output.status.success(), status: output.status.to_string(), text: tail(text.trim(), MAX_OUTPUT) })
}

struct Group(Option<u32>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            signal_group(pid, libc::SIGKILL);
        }
    }
}
