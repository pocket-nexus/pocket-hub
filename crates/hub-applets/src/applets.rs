//! The applets installed from source.
//!
//! ```text
//! <home>/applets/<id>/applet.json      where it came from and its packages
//! <home>/applets/<id>/source/          its source tree, as fetched
//! <home>/applets/<id>/packages/        <target>-<hash>.pocket, one per device target
//! <home>/applets-staging/              applets being installed
//! <home>/cache/applets/<id>-<target>/  the compiler's outputs, which it reuses
//! ```
//!
//! **The source stays**, so that a device paired later, or a Hub with a newer
//! compiler, gets its package without the network and from what the owner
//! installed. An applet is replaced as a whole: a compile that fails leaves
//! the one that was there.
//!
//! A package's name holds its hash: a device that is downloading one while
//! the applet is compiled again reads the file it opened.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pocket_hub_applet_store::link::{BuiltApplets, BuiltFile};
use pocket_hub_applet_store::package;
use pocket_hub_applet_store::pager::Row;
use pocket_hub_services::{Hosts, Source, SourceError, Submodule, ToolError, epoch_ms, private_dir, random_hex, run_bun, write_atomic};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::toolchain::{Ready, Toolchain, ToolchainError};

const RECORD: &str = "applet.json";
const MANIFEST: &str = "pocket.app.json";
/// The compile of one applet for one target. Machine code of a large applet
/// takes half a minute on a recent computer.
const COMPILE_LIMIT: Duration = Duration::from_secs(15 * 60);
const INSTALL_LIMIT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltPackage {
    /// The name in the applet's `packages` folder.
    pub file: String,
    pub bytes: u64,
    /// The footer hash a device checks an install against, 16 hex digits.
    pub hash: String,
    /// The applet's name on the device.
    pub output: String,
    /// What the compiler left out and why, for the owner.
    pub note: Option<String>,
}

/// The last compile for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Build {
    /// The compiler that ran (`Toolchain::id`).
    pub toolchain: String,
    /// Epoch milliseconds.
    pub at: i64,
    pub package: Option<BuiltPackage>,
    /// Why there is no package.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Applet {
    pub id: String,
    pub title: String,
    pub version: String,
    pub summary: String,
    /// Where it was installed from, as `Source` writes it.
    pub source: String,
    /// The applet's folder in its source tree.
    pub folder: PathBuf,
    /// Epoch milliseconds.
    pub installed_at: i64,
    /// By device target.
    pub builds: BTreeMap<String, Build>,
}

/// What an install is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Toolchain,
    Fetching,
    Compiling,
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("no device is paired, so there is nothing to compile the applet for")]
    NoTargets,
    #[error(transparent)]
    Toolchain(#[from] ToolchainError),
    #[error("{0}")]
    Source(#[from] SourceError),
    #[error("{0} is not an applet: {1}")]
    NotAnApplet(String, String),
    /// No target got a package.
    #[error("{0}")]
    Compile(String),
    #[error("{0}")]
    Io(#[from] io::Error),
}

struct State {
    applets: BTreeMap<String, Applet>,
    /// Targets being compiled for in the background.
    pending: HashSet<String>,
}

pub struct Applets {
    home: PathBuf,
    toolchain: Toolchain,
    hosts: Hosts,
    /// One install, background compile or removal at a time.
    lock: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    changed: broadcast::Sender<()>,
}

/// An id as a folder name: the characters the app contract's schema allows.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.starts_with('.') && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// A target as a part of a file name.
fn valid_target(target: &str) -> bool {
    valid_id(target) && target.len() <= 64
}

/// The compiler brings Pocket Shell itself, and links it where a repository
/// has it as a submodule.
fn provided(module: &Submodule) -> bool {
    module.owner == "pocket-nexus" && matches!(module.repo.as_str(), "pocket-shell" | "pocketjs")
}

struct Identity {
    id: String,
    title: String,
    version: String,
    summary: String,
}

/// What Hub reads of an app contract; the compiler checks all of it.
fn identity(folder: &Path, source: &str) -> Result<Identity, BuildError> {
    let not = |why: String| BuildError::NotAnApplet(source.to_owned(), why);
    let text = fs::read(folder.join(MANIFEST)).map_err(|_| not(format!("it has no {MANIFEST}")))?;
    let manifest: serde_json::Value = serde_json::from_slice(&text).map_err(|error| not(format!("{MANIFEST} is not JSON ({error})")))?;
    let field = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    let id = field(&manifest["id"]);
    if !valid_id(&id) {
        return Err(not(format!("{MANIFEST} has no usable id")));
    }
    if !manifest["applet"].is_object() {
        return Err(not(format!("{MANIFEST} has no applet section")));
    }
    let summary = field(&manifest["applet"]["summary"]).split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(Identity { id, title: field(&manifest["title"]), version: field(&manifest["version"]), summary })
}

/// Why the compiler ended: the lines from its own last error on, else all it said.
fn reason(text: &str) -> String {
    let own = text.rfind("pocket-shell: ").map(|at| &text[at + "pocket-shell: ".len()..]);
    own.unwrap_or(text).trim().to_owned()
}

impl Applets {
    pub fn open(home: impl Into<PathBuf>, toolchain: Toolchain, hosts: Hosts) -> Arc<Self> {
        let home = home.into();
        // What an install interrupted by a crash left.
        let _ = fs::remove_dir_all(home.join("applets-staging"));
        let mut applets = BTreeMap::new();
        for entry in fs::read_dir(home.join("applets")).into_iter().flatten().flatten() {
            let read = fs::read(entry.path().join(RECORD)).map_err(|error| error.to_string());
            match read.and_then(|bytes| serde_json::from_slice::<Applet>(&bytes).map_err(|error| error.to_string())) {
                Ok(applet) if entry.file_name().to_str() == Some(&applet.id) => {
                    applets.insert(applet.id.clone(), applet);
                }
                Ok(applet) => tracing::warn!(id = applet.id, folder = %entry.path().display(), "an applet's record does not match its folder"),
                Err(error) => tracing::warn!(folder = %entry.path().display(), %error, "an applet's record cannot be read"),
            }
        }
        Arc::new(Self { home, toolchain, hosts, lock: tokio::sync::Mutex::new(()), state: Mutex::new(State { applets, pending: HashSet::new() }), changed: broadcast::channel(16).0 })
    }

    fn folder(&self, id: &str) -> PathBuf {
        self.home.join("applets").join(id)
    }

    /// Every applet, by id.
    pub fn list(&self) -> Vec<Applet> {
        self.state.lock().unwrap().applets.values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Applet> {
        self.state.lock().unwrap().applets.get(id).cloned()
    }

    /// The package of `id` for `target`.
    pub fn package_path(&self, id: &str, package: &BuiltPackage) -> PathBuf {
        self.folder(id).join("packages").join(&package.file)
    }

    /// Fetches `source`, compiles the applet in it for `targets` and offers it
    /// to devices of those targets, in place of the version that was there.
    /// It is installed when one target got a package; a target that did not
    /// keeps the reason.
    pub async fn install(self: &Arc<Self>, source: &Source, targets: &[String], progress: &mut (dyn FnMut(Stage, String) + Send)) -> Result<Applet, BuildError> {
        if targets.is_empty() {
            return Err(BuildError::NoTargets);
        }
        let _guard = self.lock.lock().await;
        let ready = self.toolchain.ensure(&mut |message| progress(Stage::Toolchain, message)).await?;
        let staging = self.home.join("applets-staging").join(random_hex());
        private_dir(staging.parent().expect("the staging folder"))?;
        fs::create_dir_all(&staging)?;
        let result = self.install_staged(&ready, source, targets, &staging, progress).await;
        let _ = fs::remove_dir_all(&staging);
        if result.is_ok() {
            let _ = self.changed.send(());
        }
        result
    }

    async fn install_staged(&self, ready: &Ready, source: &Source, targets: &[String], staging: &Path, progress: &mut (dyn FnMut(Stage, String) + Send)) -> Result<Applet, BuildError> {
        progress(Stage::Fetching, format!("Fetching {source}."));
        let tree = source.fetch_tree(&self.home, &self.hosts, &staging.join("source"), &provided).await?;
        let found = identity(&tree.root.join(&tree.folder), &source.to_string())?;
        self.install_dependencies(ready, &tree.root, &tree.folder).await?;
        let mut applet = Applet {
            id: found.id,
            title: found.title,
            version: found.version,
            summary: found.summary,
            source: source.to_string(),
            folder: tree.folder,
            installed_at: epoch_ms(),
            builds: BTreeMap::new(),
        };
        for target in targets {
            progress(Stage::Compiling, format!("Compiling {} {} for {target}.", applet.title, applet.version));
            let build = self.compile(ready, &applet, staging, target).await?;
            applet.builds.insert(target.clone(), build);
        }
        if applet.builds.values().all(|build| build.package.is_none()) {
            let reasons: Vec<String> = applet.builds.iter().map(|(target, build)| format!("for {target}: {}", build.error.as_deref().unwrap_or_default())).collect();
            return Err(BuildError::Compile(reasons.join("\n")));
        }
        write_atomic(&staging.join(RECORD), &serde_json::to_vec_pretty(&applet).expect("a record"))?;
        let folder = self.folder(&applet.id);
        fs::create_dir_all(folder.parent().expect("the applets' folder"))?;
        // Moved aside, not deleted: a device may be reading its package.
        let replaced = staging.with_file_name(random_hex());
        let there = folder.exists();
        if there {
            fs::rename(&folder, &replaced)?;
        }
        if let Err(error) = fs::rename(staging, &folder) {
            if there {
                fs::rename(&replaced, &folder)?;
            }
            return Err(error.into());
        }
        let _ = fs::remove_dir_all(&replaced);
        self.state.lock().unwrap().applets.insert(applet.id.clone(), applet.clone());
        tracing::info!(applet = applet.id, version = applet.version, source = applet.source, "an applet was installed from source");
        Ok(applet)
    }

    /// `bun install` where a `package.json` with dependencies has a lockfile
    /// beside it: the applet's folder, then the top of its repository. Only
    /// what an applet runs on, and no script of it.
    async fn install_dependencies(&self, ready: &Ready, root: &Path, folder: &Path) -> Result<(), BuildError> {
        let mut places = vec![root.join(folder)];
        if !folder.as_os_str().is_empty() {
            places.push(root.to_path_buf());
        }
        for place in places {
            let needs = fs::read(place.join("package.json")).ok().and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok()).is_some_and(|package| package["dependencies"].as_object().is_some_and(|names| !names.is_empty()));
            if !needs || !place.join("bun.lock").is_file() {
                continue;
            }
            match run_bun(&ready.bun, ["install", "--frozen-lockfile", "--production", "--ignore-scripts"], &place, INSTALL_LIMIT).await {
                Ok(ran) if ran.success => {}
                Ok(ran) => return Err(BuildError::Compile(format!("the applet's dependencies could not be installed ({}):\n{}", ran.status, ran.text))),
                Err(ToolError::Timeout(seconds)) => return Err(BuildError::Compile(format!("installing the applet's dependencies did not finish in {seconds} s"))),
                Err(ToolError::Io(error)) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// One compile. `at` holds the applet's `source` and gets its `packages`.
    /// A compiler that refuses is a `Build` with its reason; the error is this
    /// computer's.
    async fn compile(&self, ready: &Ready, applet: &Applet, at: &Path, target: &str) -> Result<Build, BuildError> {
        let build = |outcome: Result<BuiltPackage, String>| {
            let (package, error) = match outcome {
                Ok(package) => (Some(package), None),
                Err(error) => (None, Some(error)),
            };
            Build { toolchain: self.toolchain.id().to_owned(), at: epoch_ms(), package, error }
        };
        if !valid_target(target) {
            return Ok(build(Err(format!("{target} names no device"))));
        }
        let root = at.join("source");
        let packages = at.join("packages");
        fs::create_dir_all(&packages)?;
        let made = packages.join(format!(".{}", random_hex()));
        let work = self.home.join("cache").join("applets").join(format!("{}-{target}", applet.id));
        fs::create_dir_all(&work)?;
        let source = root.join(&applet.folder);
        let program = ready.root.join("cli/pocket-shell.ts");
        let args: Vec<&std::ffi::OsStr> = vec![
            program.as_os_str(), "applet".as_ref(), "--root".as_ref(), root.as_os_str(), "--source".as_ref(), source.as_os_str(),
            "--target".as_ref(), target.as_ref(), "--output".as_ref(), made.as_os_str(), "--work".as_ref(), work.as_os_str(),
        ];
        let started = std::time::Instant::now();
        let ran = match run_bun(&ready.bun, args, &root, COMPILE_LIMIT).await {
            Ok(ran) => ran,
            Err(ToolError::Timeout(seconds)) => return Ok(build(Err(format!("the compiler did not finish in {seconds} s")))),
            Err(ToolError::Io(error)) => return Err(error.into()),
        };
        if !ran.success {
            let _ = fs::remove_file(&made);
            return Ok(build(Err(reason(&ran.text))));
        }
        let bytes = fs::read(&made)?;
        let facts = package::read(&bytes).map_err(|why| BuildError::Compile(format!("the compiler's package cannot be read: {why}")))?;
        let Some(variant) = facts.variant(target).filter(|variant| variant.id == applet.id) else {
            return Err(BuildError::Compile(format!("the compiler's package is not {} for {target}", applet.id)));
        };
        let file = format!("{target}-{}.pocket", facts.hash);
        fs::rename(&made, packages.join(&file))?;
        let note = ran.text.lines().find_map(|line| line.trim().strip_prefix("• ")).map(str::to_owned);
        tracing::info!(applet = applet.id, target, bytes = facts.bytes, seconds = started.elapsed().as_secs(), "an applet was compiled");
        Ok(build(Ok(BuiltPackage { file, bytes: facts.bytes, hash: facts.hash.clone(), output: variant.output.clone(), note })))
    }

    /// The applets that have no package this Hub's compiler made for
    /// `target`, and were not refused one by it.
    fn missing(&self, target: &str) -> Vec<Applet> {
        self.state.lock().unwrap().applets.values().filter(|applet| applet.builds.get(target).is_none_or(|build| build.toolchain != self.toolchain.id())).cloned().collect()
    }

    /// Compiles, in the background, what `target` lacks: a device paired
    /// after an install, or a Hub with a newer compiler.
    pub fn compile_for(self: &Arc<Self>, target: &str) {
        if !valid_target(target) || self.missing(target).is_empty() || !self.state.lock().unwrap().pending.insert(target.to_owned()) {
            return;
        }
        let (this, target) = (self.clone(), target.to_owned());
        tokio::spawn(async move {
            if let Err(error) = this.compile_missing(&target).await {
                tracing::warn!(target, %error, "the installed applets could not be compiled for a device");
            }
            this.state.lock().unwrap().pending.remove(&target);
        });
    }

    async fn compile_missing(&self, target: &str) -> Result<(), BuildError> {
        let _guard = self.lock.lock().await;
        let ready = self.toolchain.ensure(&mut |message| tracing::info!("{message}")).await?;
        for mut applet in self.missing(target) {
            let folder = self.folder(&applet.id);
            let build = self.compile(&ready, &applet, &folder, target).await?;
            if let Some(error) = &build.error {
                tracing::warn!(applet = applet.id, target, error, "an applet has no package for a device");
            }
            let old = applet.builds.insert(target.to_owned(), build);
            write_atomic(&folder.join(RECORD), &serde_json::to_vec_pretty(&applet).expect("a record"))?;
            let now = applet.builds[target].package.as_ref().map(|package| package.file.clone());
            if let Some(old) = old.and_then(|build| build.package).filter(|old| now.as_ref() != Some(&old.file)) {
                let _ = fs::remove_file(folder.join("packages").join(old.file));
            }
            self.state.lock().unwrap().applets.insert(applet.id.clone(), applet);
            let _ = self.changed.send(());
        }
        Ok(())
    }

    /// Removes the applet from this computer; devices keep the copy they
    /// have. False when it was not installed.
    pub async fn remove(&self, id: &str) -> io::Result<bool> {
        let _guard = self.lock.lock().await;
        let Some(applet) = self.state.lock().unwrap().applets.remove(id) else { return Ok(false) };
        let result = fs::remove_dir_all(self.folder(id));
        for target in applet.builds.keys() {
            let _ = fs::remove_dir_all(self.home.join("cache").join("applets").join(format!("{id}-{target}")));
        }
        let _ = self.changed.send(());
        result.map(|()| true)
    }
}

/// What the link's `catalog` and `install` serve (link specification §6.4).
impl BuiltApplets for Applets {
    fn rows(&self, target: &str) -> Vec<Row> {
        let state = self.state.lock().unwrap();
        let row = |applet: &Applet| {
            let package = applet.builds.get(target)?.package.as_ref()?;
            Some(Row {
                id: applet.id.clone(),
                title: applet.title.clone(),
                version: applet.version.clone(),
                summary: applet.summary.clone(),
                output: package.output.clone(),
                hash: package.hash.clone(),
                bytes: package.bytes,
            })
        };
        state.applets.values().filter_map(row).collect()
    }

    fn file(&self, app: &str, target: &str) -> Option<BuiltFile> {
        let applet = self.get(app)?;
        let package = applet.builds.get(target)?.package.as_ref()?;
        Some(BuiltFile { path: self.package_path(app, package), hash: package.hash.clone(), bytes: package.bytes })
    }

    fn wanted(self: Arc<Self>, target: &str) {
        self.compile_for(target);
    }

    fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changed.subscribe()
    }
}
