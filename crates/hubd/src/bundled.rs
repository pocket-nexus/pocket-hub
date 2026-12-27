//! The services Hub brings: packages of `services/` built into this binary
//! and installed at start under this Hub's version, like any other package.
//! One whose name in `https://companion.pocket/<name>/` another installed service
//! answers is left out: the owner's own takes its place.

use std::fs;
use std::io;
use std::path::Path;

use pocket_hub_services::{InstallError, Supervisor};

use crate::VERSION;

struct Package {
    id: &'static str,
    folder: &'static str,
    manifest: &'static str,
    files: &'static [(&'static str, &'static str)],
}

const PACKAGES: &[Package] = &[Package {
    id: "dev.pocket-nexus.hub.store",
    folder: "store",
    manifest: include_str!("../../../services/store/pocket.service.json"),
    files: &[
        ("service.ts", include_str!("../../../services/store/service.ts")),
        ("documents.ts", include_str!("../../../services/store/documents.ts")),
    ],
}];

/// Installs each package this version of Hub has not installed yet.
pub async fn install(home: &Path, supervisor: &Supervisor) {
    for package in PACKAGES {
        if supervisor.registry().get(package.id).is_some_and(|service| service.version == VERSION) {
            continue;
        }
        let source = home.join("cache").join("bundled").join(package.folder);
        let written = write(package, &source);
        let result = match written {
            Ok(()) => supervisor.install(&source).await.map(drop),
            Err(error) => Err(InstallError::Io(error)),
        };
        let _ = fs::remove_dir_all(&source);
        match result {
            Ok(()) => {}
            Err(InstallError::HttpNameTaken(other, name)) => tracing::info!(id = package.id, name, other, "another service has the name of one Hub brings"),
            Err(error) => tracing::warn!(id = package.id, %error, "a service Hub brings could not be installed"),
        }
    }
}

fn write(package: &Package, folder: &Path) -> io::Result<()> {
    let _ = fs::remove_dir_all(folder);
    fs::create_dir_all(folder)?;
    fs::write(folder.join("pocket.service.json"), package.manifest.replace("\"0.0.0\"", &format!("{VERSION:?}")))?;
    for (path, content) in package.files {
        fs::write(folder.join(path), content)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pocket_hub_services::Manifest;

    /// A file added to a package must be added to `PACKAGES` too.
    #[test]
    fn every_package_is_whole_and_has_this_version() {
        let home = tempfile::tempdir().unwrap();
        for package in PACKAGES {
            let folder = home.path().join(package.folder);
            write(package, &folder).unwrap();
            let manifest = Manifest::read(&folder).unwrap();
            assert_eq!((manifest.id.as_str(), manifest.version.as_str()), (package.id, VERSION));
            let on_disk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../services").join(package.folder);
            let mut expected: Vec<String> = fs::read_dir(on_disk).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).filter(|name| !name.ends_with(".test.ts")).collect();
            let mut written: Vec<String> = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
            expected.sort();
            written.sort();
            assert_eq!(expected, written);
        }
    }
}
