//! `pocket-hub daemon`: the core as this computer's daemon. `start`, `stop`,
//! `restart`, `status` and `logs` are about the one of `<home>`; `enable` and
//! `disable` are about its start at login, which launchd (macOS) or systemd's
//! user instance (Linux) does.
//!
//! The system's entry runs `pocket-hubd --home <home>` with the `PATH` and the
//! `POCKET_HUB_…` settings `enable` was run with, and starts it again when it
//! fails. A core that was told to stop ends with status 0 and stays stopped
//! until the next login.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use clap::Subcommand;
use pocket_hub_api::types::*;
use pocket_hub_api::{Client, methods, paths};
use serde_json::{Value, json};

use crate::output::{self, Out};
use crate::{Failure, Outcome, connect, decode, interrupted};

/// How long `stop` waits for the core to be gone: its links' close drain and
/// its services' stop (5 s, then SIGTERM, 5 s, then SIGKILL) fit.
const STOP_WAIT: Duration = Duration::from_secs(20);
const FOLLOW_EVERY: Duration = Duration::from_millis(200);

#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    /// Start Pocket Hub in the background, unless it runs.
    Start,
    /// Stop it: its links close, its services stop.
    Stop,
    /// Stop it, when it runs, and start the version of this program.
    Restart,
    /// Whether it runs, and what it serves. Starts nothing.
    Status,
    /// Its log.
    Logs {
        /// Keep printing new lines (Ctrl-C ends).
        #[arg(short, long)]
        follow: bool,
        /// How many of the last lines to print first.
        #[arg(long, default_value_t = 200)]
        tail: usize,
    },
    /// Start it at every login from now on, and now.
    Enable,
    /// Do not start it at login any more. One that runs keeps running.
    Disable,
}

pub async fn run(home: &Path, out: &Out, command: DaemonCommand) -> Outcome {
    let home = &std::path::absolute(home).map_err(|error| Failure::Other(format!("The current folder cannot be read: {error}.")))?;
    match command {
        DaemonCommand::Start => start(home, out).await,
        DaemonCommand::Stop => {
            stop(home, connect::connect(home, false).await?).await?;
            let login = AtLogin::of(home)?.enabled();
            out.result(&json!({}), || Ok(format!("Pocket Hub stopped.{}", if login { " It starts again at the next login (pocket-hub daemon disable ends that)." } else { "" })))
        }
        DaemonCommand::Restart => {
            if let Ok(client) = connect::connect(home, false).await {
                stop(home, client).await?;
            }
            start(home, out).await
        }
        DaemonCommand::Status => {
            let client = connect::connect(home, false).await?;
            report(home, out, &client, None).await
        }
        DaemonCommand::Logs { follow, tail } => logs(&home.join("logs").join("hubd.log"), out, follow, tail).await,
        DaemonCommand::Enable => {
            let login = AtLogin::of(home)?;
            login.enable(&connect::core_program(home)?, home).await?;
            // The system starts the core; one that already ran goes on.
            let deadline = Instant::now() + STOP_WAIT;
            let client = loop {
                match connect::connect(home, false).await {
                    Ok(client) => break client,
                    Err(error) if Instant::now() >= deadline => return Err(error.into()),
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            };
            report(home, out, &client, None).await
        }
        DaemonCommand::Disable => {
            let was = AtLogin::of(home)?.disable()?;
            out.result(&json!({}), || Ok(if was { "Pocket Hub no longer starts at login." } else { "Pocket Hub does not start at login." }.into()))
        }
    }
}

async fn start(home: &Path, out: &Out) -> Outcome {
    let (client, started) = match connect::connect(home, false).await {
        Ok(client) => (client, false),
        Err(_) => (connect::connect(home, true).await?, true),
    };
    if started {
        // The first service needs Bun; downloaded here, it is waited for
        // here and not on a device.
        let call = client.start(methods::SERVICES_RUNTIME, &RuntimeParams { install: Some(true) }).await?;
        let bar = out.bar("Downloading Bun");
        let result = call
            .finish_with(|progress| {
                if let Ok(progress) = serde_json::from_value::<RuntimeProgress>(progress) {
                    bar.set(progress.done, progress.total, "");
                }
            })
            .await;
        bar.done();
        if let Err(error) = result {
            out.note(&format!("Services cannot run yet: {error} Hub tries again when one is installed (pocket-hub runtime --install tries now)."));
        }
    }
    report(home, out, &client, Some(started)).await
}

async fn stop(home: &Path, client: Client) -> Outcome {
    client.call(methods::SHUTDOWN, &json!({})).await?;
    // The answer comes before the core has stopped its links and services: it
    // is gone when it has closed this connection and removed its socket (§1
    // "Starting and stopping the core").
    let socket = paths::socket_path(home);
    let gone = async {
        client.closed().await;
        while socket.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    if tokio::time::timeout(STOP_WAIT, gone).await.is_err() {
        return Err(Failure::Other(format!("Pocket Hub accepted the stop but had not stopped {} s later ({} is still there).", STOP_WAIT.as_secs(), socket.display())));
    }
    Ok(())
}

/// What `start`, `status` and `enable` print; with `--json`
/// `{status, atLogin, started?}`, where `status` is `hub.status`'s result.
async fn report(home: &Path, out: &Out, client: &Client, started: Option<bool>) -> Outcome {
    let status = client.call(methods::STATUS, &json!({})).await?;
    let login = AtLogin::of(home)?.enabled();
    let mut value = json!({"status": status, "atLogin": login});
    if let Some(started) = started {
        value["started"] = started.into();
    }
    let devices = client.call_as::<DeviceList>(methods::DEVICES_LIST, &json!({})).await?;
    let services = client.call_as::<ServiceList>(methods::SERVICES_LIST, &json!({})).await?;
    let hub: HubStatus = decode(&status)?;
    let mine = env!("CARGO_PKG_VERSION");
    out.result(&value, || {
        let mut text = match started {
            Some(true) => "Pocket Hub started.\n",
            Some(false) => "Pocket Hub already runs.\n",
            None => "",
        }
        .to_owned();
        text.push_str(&output::status(&hub, &devices, &services)?);
        text.push_str(&format!("\nAt login: {}", if login { "starts" } else { "does not start (pocket-hub daemon enable)" }));
        if devices.devices.is_empty() {
            text.push_str("\n\nPair a device: on it, open the pairing page and choose this computer; then run pocket-hub pair.");
        }
        Ok(text)
    })?;
    if hub.version != mine {
        out.note(&format!("Pocket Hub {} is what runs; this program is {mine}. pocket-hub daemon restart replaces it.", hub.version));
    }
    Ok(())
}

/// The last `tail` lines of the log, then its new ones with `follow`. The
/// core starts a new file at 4 MiB; the lines go on from there.
async fn logs(path: &Path, out: &Out, follow: bool, tail: usize) -> Outcome {
    let print = |line: &str| {
        out.event(&json!({"text": line}), |event: &Value| event["text"].as_str().unwrap_or_default().to_owned());
    };
    let unreadable = |error: std::io::Error| Failure::Other(format!("The log {} cannot be read: {error}.", path.display()));
    let mut file = fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(unreadable)?;
    // A line still being written waits for its end.
    let whole = if follow { bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1) } else { bytes.len() };
    let text = String::from_utf8_lossy(&bytes[..whole]).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    for line in &lines[lines.len().saturating_sub(tail)..] {
        print(line);
    }
    let mut rest = bytes.split_off(whole);
    if !follow {
        return Ok(());
    }
    loop {
        tokio::select! {
            _ = interrupted() => return Ok(()),
            _ = tokio::time::sleep(FOLLOW_EVERY) => {}
        }
        // What the open file still got comes before the lines of its successor.
        let successor = fs::metadata(path).ok().zip(file.metadata().ok()).is_some_and(|(now, open)| now.ino() != open.ino());
        file.read_to_end(&mut rest).map_err(unreadable)?;
        if successor {
            file = fs::File::open(path).map_err(unreadable)?;
            file.seek(SeekFrom::Start(0)).map_err(unreadable)?;
        }
        while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = rest.drain(..=end).collect();
            print(String::from_utf8_lossy(&line[..end]).trim_end_matches('\r'));
        }
    }
}

/// The system's entry that starts the core of one home at login.
struct AtLogin {
    /// launchd's label, or systemd's unit without `.service`.
    label: String,
    file: PathBuf,
}

const LABEL: &str = "nexus.pocket.hub.daemon";

impl AtLogin {
    fn of(home: &Path) -> Result<Self, Failure> {
        let user = std::env::var_os("HOME").filter(|home| !home.is_empty()).map(PathBuf::from).ok_or_else(|| Failure::Other("HOME is not set.".into()))?;
        let config = std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()).map(PathBuf::from);
        let default = paths::default_home(std::env::var_os("HOME"), std::env::var_os("XDG_STATE_HOME"));
        let label = label(home, default.as_deref());
        let file = if cfg!(target_os = "macos") {
            user.join("Library/LaunchAgents").join(format!("{label}.plist"))
        } else {
            config.unwrap_or_else(|| user.join(".config")).join("systemd/user").join(format!("{label}.service"))
        };
        Ok(Self { label, file })
    }

    fn enabled(&self) -> bool {
        self.file.is_file()
    }

    async fn enable(&self, program: &Path, home: &Path) -> Outcome {
        let mut settings: Vec<(String, String)> = std::env::vars().filter(|(name, _)| name == "PATH" || (name.starts_with("POCKET_HUB_") && name != paths::HOME_ENV)).collect();
        settings.sort();
        let text = if cfg!(target_os = "macos") { launch_agent(&self.label, program, home, &settings) } else { systemd_unit(program, home, &settings) };
        let changed = fs::read_to_string(&self.file).ok().as_deref() != Some(text.as_str());
        if changed {
            let folder = self.file.parent().expect("a file in a folder");
            fs::create_dir_all(folder).and_then(|()| fs::write(&self.file, &text)).map_err(|error| Failure::Other(format!("{} cannot be written: {error}.", self.file.display())))?;
        }
        let done = if cfg!(target_os = "macos") {
            let (domain, target) = self.launchd();
            let loaded = system(Command::new("launchctl").arg("print").arg(&target)).is_ok();
            if loaded && !changed {
                return Ok(());
            }
            if loaded {
                // Ends the core launchd runs from the old entry.
                system(Command::new("launchctl").arg("bootout").arg(&target))?;
                let deadline = Instant::now() + STOP_WAIT;
                while system(Command::new("launchctl").arg("print").arg(&target)).is_ok() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            system(Command::new("launchctl").arg("bootstrap").arg(domain).arg(&self.file))
        } else {
            system(Command::new("systemctl").args(["--user", "daemon-reload"])).and_then(|()| system(Command::new("systemctl").args(["--user", "enable", "--now"]).arg(format!("{}.service", self.label))))
        };
        done.inspect_err(|_| {
            let _ = fs::remove_file(&self.file);
        })
    }

    /// Whether it was enabled. launchd ends the core it started when its entry
    /// is unloaded, so the entry stays loaded until the login ends: only its
    /// file goes.
    fn disable(&self) -> Result<bool, Failure> {
        if !self.enabled() {
            return Ok(false);
        }
        if !cfg!(target_os = "macos") {
            system(Command::new("systemctl").args(["--user", "disable"]).arg(format!("{}.service", self.label)))?;
        }
        fs::remove_file(&self.file).map_err(|error| Failure::Other(format!("{} cannot be removed: {error}.", self.file.display())))?;
        Ok(true)
    }

    fn launchd(&self) -> (String, String) {
        // SAFETY: getuid has no preconditions.
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let target = format!("{domain}/{}", self.label);
        (domain, target)
    }
}

/// The default home has the plain label; another home's names it, so two
/// homes have two entries.
fn label(home: &Path, default: Option<&Path>) -> String {
    if Some(home) == default {
        return LABEL.into();
    }
    let name: String = home.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    format!("{LABEL}.{}", name.trim_matches('-'))
}

fn launch_agent(label: &str, program: &Path, home: &Path, settings: &[(String, String)]) -> String {
    let text = |value: &str| value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let environment: String = settings.iter().map(|(name, value)| format!("    <key>{}</key>\n    <string>{}</string>\n", text(name), text(value))).collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>--home</string>
    <string>{}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
{environment}  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
"#,
        text(label),
        text(&program.to_string_lossy()),
        text(&home.to_string_lossy()),
    )
}

fn systemd_unit(program: &Path, home: &Path, settings: &[(String, String)]) -> String {
    let quoted = |value: &str| format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"));
    // `$` starts a variable in a command line and not in Environment=.
    let argument = |path: &Path| quoted(&path.to_string_lossy()).replace('$', "$$");
    let environment: String = settings.iter().map(|(name, value)| format!("Environment={}\n", quoted(&format!("{name}={value}")))).collect();
    format!("[Unit]\nDescription=Pocket Hub\n\n[Service]\nExecStart={} --home {}\n{environment}Restart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n", argument(program), argument(home))
}

/// Runs one of the system's programs; what it says when it fails is the error.
fn system(command: &mut Command) -> Outcome {
    let name = command.get_program().to_string_lossy().into_owned();
    let output = command.output().map_err(|error| Failure::Other(format!("{name} could not be run: {error}.")))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let arguments: Vec<_> = command.get_args().map(|arg| arg.to_string_lossy()).collect();
    Err(Failure::Other(format!("{name} {} failed ({}): {said}", arguments.join(" "), output.status)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_home_has_another_entry() {
        let default = Path::new("/Users/a/hub");
        assert_eq!(label(default, Some(default)), "nexus.pocket.hub.daemon");
        assert_eq!(label(Path::new("/tmp/my hub"), Some(default)), "nexus.pocket.hub.daemon.tmp-my-hub");
    }

    #[test]
    fn the_entries_carry_any_path() {
        let settings = [("PATH".to_owned(), "/a & b:/bin".to_owned())];
        let agent = launch_agent("l", Path::new("/a <b>/pocket-hubd"), Path::new("/h & h"), &settings);
        assert!(agent.contains("<string>/a &lt;b&gt;/pocket-hubd</string>\n    <string>--home</string>\n    <string>/h &amp; h</string>"), "{agent}");
        assert!(agent.contains("<key>PATH</key>\n    <string>/a &amp; b:/bin</string>"), "{agent}");
        let unit = systemd_unit(Path::new("/a $b/pocket-hubd"), Path::new("/100%"), &settings);
        assert!(unit.contains("ExecStart=\"/a $$b/pocket-hubd\" --home \"/100%%\"\nEnvironment=\"PATH=/a & b:/bin\"\n"), "{unit}");
    }
}
