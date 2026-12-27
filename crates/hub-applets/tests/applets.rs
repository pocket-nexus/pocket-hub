//! Installing applets from source folders with a stand-in for the compiler:
//! a Pocket Shell checkout whose `applet` command hands out the packages the
//! test put into the applet's folder. The Bun is the system's.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pocket_hub_applet_store::link::BuiltApplets;
use pocket_hub_applet_store::test_support::build_package;
use pocket_hub_applets::{Applet, Applets, BuildError, Stage, Toolchain, ToolchainConfig};
use pocket_hub_services::{Hosts, Source};
use tempfile::TempDir;

const ID: &str = "dev.test.notes";

/// Copies `<source>/<target>.pocket` to the output, or refuses as Pocket
/// Shell does; `<source>/note` is what it says about the build. Each run adds
/// its target to `runs` beside itself.
const COMPILER: &str = r#"
import { appendFileSync, copyFileSync, existsSync, readFileSync } from "node:fs";
const [command, ...rest] = process.argv.slice(2);
const flag = (name: string) => rest[rest.indexOf(name) + 1]!;
const source = flag("--source"), target = flag("--target");
appendFileSync(import.meta.dir + "/runs", `${command} ${target}\n`);
const made = `${source}/${target}.pocket`;
if (!existsSync(made)) {
  console.error(`compiling\npocket-shell: ${target} has no camera`);
  process.exit(1);
}
if (existsSync(`${source}/note`)) console.log(`  • ${readFileSync(`${source}/note`, "utf8")}`);
copyFileSync(made, flag("--output"));
"#;

struct Fixture {
    dir: TempDir,
}

fn system_bun() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|dir| dir.join("bun")).find(|bun| bun.is_file()).expect("the tests run the stand-in compiler on the system's bun")
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("ph a").tempdir_in("/tmp").unwrap();
        let cli = dir.path().join("shell/cli");
        std::fs::create_dir_all(&cli).unwrap();
        std::fs::write(cli.join("applet.ts"), "").unwrap();
        std::fs::write(cli.join("pocket-shell.ts"), COMPILER).unwrap();
        Self { dir }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn open(&self) -> Arc<Applets> {
        let config = ToolchainConfig { checkout: Some(self.dir.path().join("shell")), bun: Some(system_bun()), hosts: Hosts::default() };
        Applets::open(self.home(), Toolchain::new(self.home(), config), Hosts::default())
    }

    /// The applet's source, with a package for each of `targets`.
    fn source(&self, version: &str, targets: &[&str]) -> Source {
        let folder = self.dir.path().join("notes");
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let manifest = serde_json::json!({"pocket": 2, "id": ID, "title": "Notes", "version": version, "applet": {"version": 1, "summary": "Short\n notes."}});
        std::fs::write(folder.join("pocket.app.json"), manifest.to_string()).unwrap();
        for target in targets {
            std::fs::write(folder.join(format!("{target}.pocket")), build_package(ID, version, "Notes", &[(target, "notes-main")], 256)).unwrap();
        }
        folder.to_str().unwrap().parse().unwrap()
    }

    fn runs(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("shell/cli/runs")).unwrap_or_default().lines().map(str::to_owned).collect()
    }
}

async fn install(applets: &Arc<Applets>, source: &Source, targets: &[&str]) -> Result<Applet, BuildError> {
    let targets: Vec<String> = targets.iter().map(|target| target.to_string()).collect();
    applets.install(source, &targets, &mut |_, _| {}).await
}

fn folders(at: &Path) -> usize {
    std::fs::read_dir(at).map_or(0, |entries| entries.count())
}

#[tokio::test]
async fn an_installed_applet_is_offered_to_the_devices_it_was_compiled_for() {
    let fixture = Fixture::new();
    let applets = fixture.open();
    let mut changed = applets.subscribe();
    let mut said = Vec::new();
    let source = fixture.source("1.0.0", &["tab5-home", "3ds-dev"]);
    let applet = applets.install(&source, &["tab5-home".into(), "3ds-dev".into()], &mut |stage, message| said.push((stage, message))).await.unwrap();
    assert_eq!((applet.id.as_str(), applet.title.as_str(), applet.version.as_str(), applet.summary.as_str()), (ID, "Notes", "1.0.0", "Short notes."));
    assert_eq!(said.iter().map(|(stage, _)| *stage).collect::<Vec<_>>(), [Stage::Fetching, Stage::Compiling, Stage::Compiling]);
    assert_eq!(said[1].1, "Compiling Notes 1.0.0 for tab5-home.");
    changed.try_recv().expect("the link hears of it");

    let rows = applets.rows("tab5-home");
    let file = applets.file(ID, "tab5-home").unwrap();
    assert_eq!((rows.len(), rows[0].output.as_str(), &rows[0].hash, rows[0].bytes), (1, "notes-main", &file.hash, file.bytes));
    assert_eq!(std::fs::read(&file.path).unwrap(), std::fs::read(fixture.dir.path().join("notes/tab5-home.pocket")).unwrap());
    assert!(applets.rows("rg-ds-plus").is_empty() && applets.file(ID, "rg-ds-plus").is_none());

    // Another start of Hub finds the same.
    assert_eq!(fixture.open().list(), [applet]);
}

#[tokio::test]
async fn a_target_the_compiler_refuses_keeps_the_reason_and_the_others_are_offered() {
    let fixture = Fixture::new();
    let applets = fixture.open();
    let source = fixture.source("1.0.0", &["tab5-home"]);
    std::fs::write(fixture.dir.path().join("notes/note"), "No machine code: tsn is not installed").unwrap();
    let applet = install(&applets, &source, &["tab5-home", "3ds-dev"]).await.unwrap();
    assert_eq!(applet.builds["3ds-dev"].error.as_deref(), Some("3ds-dev has no camera"));
    assert_eq!(applet.builds["tab5-home"].package.as_ref().unwrap().note.as_deref(), Some("No machine code: tsn is not installed"));
    assert!(applets.rows("3ds-dev").is_empty());

    // The same compiler gives the same answer: a device that asks again does
    // not start it again.
    applets.compile_for("3ds-dev");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.runs(), ["applet tab5-home", "applet 3ds-dev"]);
}

#[tokio::test]
async fn an_install_that_fails_leaves_the_applet_that_was_there() {
    let fixture = Fixture::new();
    let applets = fixture.open();
    let first = install(&applets, &fixture.source("1.0.0", &["tab5-home"]), &["tab5-home"]).await.unwrap();
    let error = install(&applets, &fixture.source("2.0.0", &[]), &["tab5-home"]).await.unwrap_err();
    assert_eq!(error.to_string(), "for tab5-home: tab5-home has no camera");
    assert_eq!(applets.list(), [first]);
    assert!(applets.file(ID, "tab5-home").unwrap().path.is_file());
    assert_eq!(folders(&fixture.home().join("applets-staging")), 0);

    let second = install(&applets, &fixture.source("2.0.0", &["tab5-home"]), &["tab5-home"]).await.unwrap();
    assert_eq!((second.version.as_str(), applets.rows("tab5-home")[0].version.as_str()), ("2.0.0", "2.0.0"));
    assert_eq!(folders(&fixture.home().join("applets").join(ID).join("packages")), 1);
    assert_eq!(folders(&fixture.home().join("applets-staging")), 0);
}

#[tokio::test]
async fn what_cannot_be_installed_is_refused_before_the_compiler_runs() {
    let fixture = Fixture::new();
    let applets = fixture.open();
    let source = fixture.source("1.0.0", &["tab5-home"]);
    assert!(matches!(install(&applets, &source, &[]).await, Err(BuildError::NoTargets)));

    let manifest = fixture.dir.path().join("notes/pocket.app.json");
    for (text, why) in [
        (r#"{"id":"../up","applet":{}}"#, "no usable id"),
        (r#"{"id":"dev.test.game"}"#, "no applet section"),
        ("{", "is not JSON"),
    ] {
        std::fs::write(&manifest, text).unwrap();
        let error = install(&applets, &source, &["tab5-home"]).await.unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
    }
    std::fs::remove_file(&manifest).unwrap();
    assert!(install(&applets, &source, &["tab5-home"]).await.unwrap_err().to_string().contains("it has no pocket.app.json"));
    assert!(fixture.runs().is_empty() && applets.list().is_empty());
}

#[tokio::test]
async fn a_package_of_another_applet_is_not_offered() {
    let fixture = Fixture::new();
    let applets = fixture.open();
    let source = fixture.source("1.0.0", &["tab5-home"]);
    std::fs::write(fixture.dir.path().join("notes/tab5-home.pocket"), build_package("dev.test.other", "1.0.0", "Other", &[("tab5-home", "other-main")], 256)).unwrap();
    let error = install(&applets, &source, &["tab5-home"]).await.unwrap_err().to_string();
    assert!(error.contains("is not dev.test.notes for tab5-home"), "{error}");
    assert!(applets.list().is_empty());
}

#[tokio::test]
async fn a_device_paired_later_gets_its_package_from_the_source_hub_kept() {
    let fixture = Fixture::new();
    let applets = fixture.open();
    install(&applets, &fixture.source("1.0.0", &["tab5-home", "3ds-dev"]), &["tab5-home"]).await.unwrap();
    std::fs::remove_dir_all(fixture.dir.path().join("notes")).unwrap();
    let mut changed = applets.subscribe();
    // Its catalog is read more than once while the compiler runs.
    applets.clone().wanted("3ds-dev");
    applets.clone().wanted("3ds-dev");
    tokio::time::timeout(Duration::from_secs(20), changed.recv()).await.expect("compiled in the background").unwrap();
    assert_eq!(applets.rows("3ds-dev").len(), 1);
    assert_eq!(fixture.runs(), ["applet tab5-home", "applet 3ds-dev"]);
    assert_eq!(fixture.open().list()[0].builds.len(), 2);
}

#[tokio::test]
async fn a_newer_compiler_makes_the_packages_again() {
    let fixture = Fixture::new();
    install(&fixture.open(), &fixture.source("1.0.0", &["tab5-home"]), &["tab5-home"]).await.unwrap();
    let folder = fixture.home().join("applets").join(ID);
    let record = std::fs::read_to_string(folder.join("applet.json")).unwrap();
    std::fs::write(folder.join("applet.json"), record.replace("\"checkout\"", "\"an older one\"")).unwrap();
    // What the newer one makes is another package.
    std::fs::write(folder.join("source/tab5-home.pocket"), build_package(ID, "1.0.0", "Notes", &[("tab5-home", "notes-main")], 512)).unwrap();

    let applets = fixture.open();
    let before = applets.file(ID, "tab5-home").unwrap();
    let mut changed = applets.subscribe();
    applets.compile_for("tab5-home");
    tokio::time::timeout(Duration::from_secs(20), changed.recv()).await.expect("compiled in the background").unwrap();
    let after = applets.file(ID, "tab5-home").unwrap();
    assert!(before.hash != after.hash && after.path.is_file() && !before.path.exists());
}

#[tokio::test]
async fn a_removed_applet_leaves_nothing() {
    let fixture = Fixture::new();
    let applets = fixture.open();
    install(&applets, &fixture.source("1.0.0", &["tab5-home"]), &["tab5-home"]).await.unwrap();
    assert!(applets.remove(ID).await.unwrap());
    assert!(!applets.remove(ID).await.unwrap());
    assert!(applets.rows("tab5-home").is_empty() && fixture.open().list().is_empty());
    assert_eq!((folders(&fixture.home().join("applets")), folders(&fixture.home().join("cache/applets"))), (0, 0));
}

#[tokio::test]
async fn a_checkout_that_compiles_no_applets_is_named() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.dir.path().join("shell/cli/applet.ts")).unwrap();
    let error = install(&fixture.open(), &fixture.source("1.0.0", &["tab5-home"]), &["tab5-home"]).await.unwrap_err().to_string();
    assert!(error.contains("is not a Pocket Shell checkout that compiles applets"), "{error}");
}

/// Asks GitHub: `cargo test -p pocket-hub-applets -- --ignored`.
#[tokio::test]
#[ignore = "reaches GitHub"]
async fn the_compilers_two_commits_belong_together() {
    use pocket_hub_applets::{POCKETJS_COMMIT, SHELL_COMMIT};
    let commit = pocket_hub_services::submodule_commit(&Hosts::default(), "pocket-nexus", "pocket-shell", SHELL_COMMIT, Path::new("vendor/pocketjs")).await.unwrap();
    assert_eq!(commit, POCKETJS_COMMIT);
}
