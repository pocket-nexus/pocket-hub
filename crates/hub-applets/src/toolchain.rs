//! The compiler: Pocket Shell and the PocketJS it is built on, each at a
//! commit this Hub names, in `<home>/toolchains/<commit>`.
//!
//! A package runs on the device whose host contract it was compiled against,
//! and the contracts are in Pocket Shell beside the programs that keep them.
//! So the version of the compiler belongs to the devices' software, not to an
//! applet, and one Hub release names one.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pocket_hub_services::{BunRuntime, Hosts, RuntimeError, SourceError, ToolError, fetch_repository, private_dir, random_hex, run_bun};

pub const SHELL_COMMIT: &str = "c5987639a380bfda8e2b8583215d9bfdf3a85cf3";
/// `vendor/pocketjs` of `SHELL_COMMIT`: an archive leaves submodules out.
pub const POCKETJS_COMMIT: &str = "425b789c8603420b1a1b0941c264d84127e2e7d3";

const INSTALL_LIMIT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Default)]
pub struct ToolchainConfig {
    /// A checkout of Pocket Shell that is set up, instead of the one Hub
    /// downloads: for work on Pocket Shell itself.
    pub checkout: Option<PathBuf>,
    /// The Bun the checkout runs on, instead of the one it names.
    pub bun: Option<PathBuf>,
    pub hosts: Hosts,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolchainError {
    #[error("{0} is not a Pocket Shell checkout that compiles applets (cli/applet.ts)")]
    NotACheckout(String),
    #[error("the applet compiler could not be fetched: {0}")]
    Fetch(#[from] SourceError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error("the applet compiler could not be set up: `{command}` {why}")]
    Setup { command: String, why: String },
    #[error("the applet compiler: {0}")]
    Io(#[from] io::Error),
}

/// A compiler that can run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub root: PathBuf,
    pub bun: PathBuf,
}

pub struct Toolchain {
    home: PathBuf,
    config: ToolchainConfig,
    /// One download at a time.
    lock: tokio::sync::Mutex<()>,
}

impl Toolchain {
    pub fn new(home: impl Into<PathBuf>, config: ToolchainConfig) -> Self {
        Self { home: home.into(), config, lock: tokio::sync::Mutex::new(()) }
    }

    /// Names the compiler: a package made by another one is made again.
    pub fn id(&self) -> &str {
        if self.config.checkout.is_some() { "checkout" } else { SHELL_COMMIT }
    }

    fn folder(&self) -> PathBuf {
        self.home.join("toolchains")
    }

    /// The compiler, downloaded and set up when it is not there.
    /// `progress` gets one sentence per step.
    pub async fn ensure(&self, progress: &mut (dyn FnMut(String) + Send)) -> Result<Ready, ToolchainError> {
        let _guard = self.lock.lock().await;
        if let Some(checkout) = &self.config.checkout {
            if !compiles_applets(checkout) {
                return Err(ToolchainError::NotACheckout(checkout.display().to_string()));
            }
            return Ok(Ready { bun: self.bun(checkout, progress).await?, root: checkout.clone() });
        }
        let root = self.folder().join(SHELL_COMMIT);
        if compiles_applets(&root) {
            return Ok(Ready { bun: self.bun(&root, progress).await?, root });
        }
        private_dir(&self.folder())?;
        let staged = self.folder().join(format!(".{}", random_hex()));
        let result = self.fetch(&staged, progress).await;
        if result.is_ok() {
            self.remove_others();
            fs::rename(&staged, &root)?;
        } else {
            let _ = fs::remove_dir_all(&staged);
        }
        Ok(Ready { bun: result?, root })
    }

    async fn fetch(&self, staged: &Path, progress: &mut (dyn FnMut(String) + Send)) -> Result<PathBuf, ToolchainError> {
        progress("Downloading the applet compiler (once).".into());
        fetch_repository(&self.config.hosts, "pocket-nexus", "pocket-shell", SHELL_COMMIT, staged).await?;
        let pocketjs = staged.join("vendor/pocketjs");
        fetch_repository(&self.config.hosts, "pocket-nexus", "pocketjs", POCKETJS_COMMIT, &pocketjs).await?;
        if !compiles_applets(staged) {
            return Err(ToolchainError::NotACheckout(format!("Pocket Shell {SHELL_COMMIT}")));
        }
        let bun = self.bun(staged, progress).await?;
        progress("Setting up the applet compiler.".into());
        // What Pocket Shell's own `bun run setup` does for a checkout.
        run(&bun, &["install", "--frozen-lockfile"], &pocketjs).await?;
        run(&bun, &["scripts/setup.ts"], staged).await?;
        Ok(bun)
    }

    /// The Bun `root` runs on: the version its `.bun-version` names.
    async fn bun(&self, root: &Path, progress: &mut (dyn FnMut(String) + Send)) -> Result<PathBuf, ToolchainError> {
        if let Some(bun) = &self.config.bun {
            return Ok(bun.clone());
        }
        let version = fs::read_to_string(root.join(".bun-version"))?.trim().to_owned();
        let runtime = BunRuntime::of_version(&self.home, &version);
        if runtime.available().is_none() {
            progress(format!("Downloading Bun {version} for the applet compiler (once)."));
        }
        Ok(runtime.ensure().await?)
    }

    /// The compilers of earlier Hubs, and what an interrupted download left.
    fn remove_others(&self) {
        let Ok(entries) = fs::read_dir(self.folder()) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let old = name != SHELL_COMMIT && name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit());
            if old && let Err(error) = fs::remove_dir_all(entry.path()) {
                tracing::warn!(name, %error, "removing an old applet compiler");
            }
        }
    }
}

fn compiles_applets(root: &Path) -> bool {
    root.join("cli/applet.ts").is_file()
}

async fn run(bun: &Path, args: &[&str], folder: &Path) -> Result<(), ToolchainError> {
    let command = format!("bun {}", args.join(" "));
    match run_bun(bun, args, folder, INSTALL_LIMIT).await {
        Ok(ran) if ran.success => Ok(()),
        Ok(ran) => Err(ToolchainError::Setup { command, why: format!("failed ({}):\n{}", ran.status, ran.text) }),
        Err(ToolError::Timeout(seconds)) => Err(ToolchainError::Setup { command, why: format!("did not finish in {seconds} s") }),
        Err(ToolError::Io(error)) => Err(error.into()),
    }
}
