//! A whole source tree for a compiler, where `Source::fetch` gives one
//! package: an applet's folder imports from the rest of its repository.
//!
//! | source | the tree | the folder in it |
//! | --- | --- | --- |
//! | a folder on this computer | the repository it is in, else the folder | the folder |
//! | a `.tar.gz`, npm, an address | the archive's content | its top |
//! | `github:<owner>/<repo>/<folder>` | the repository with its submodules | `<folder>` |
//!
//! GitHub's archives leave submodules out. Hub reads `.gitmodules`, asks
//! GitHub's API for the commit the repository has at each path, and unpacks
//! that commit there; a submodule of a submodule is not fetched, and neither
//! is one the caller provides itself.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::archive;
use crate::source::{Hosts, Source, SourceError, client, download, get};
use crate::util::random_hex;

/// Never part of a source: what tools make again, and git's own files. A
/// folder with a `CACHEDIR.TAG` (cargo's `target`) says so itself.
const MADE: &[&str] = &[".git", "node_modules", "dist", ".pocket", ".pocket-build", ".cache", ".DS_Store"];

/// A submodule as `.gitmodules` names it, on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submodule {
    pub path: PathBuf,
    pub owner: String,
    pub repo: String,
}

/// A fetched tree: `root`, and the folder in it the source names (empty for
/// the root itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub root: PathBuf,
    pub folder: PathBuf,
}

/// The submodules in `text` (a `.gitmodules`) of the repository
/// `<owner>/<repo>`; the error names one Hub cannot fetch.
pub fn submodules(text: &str, owner: &str) -> Result<Vec<Submodule>, String> {
    let mut found = Vec::new();
    for section in text.split("[submodule ").skip(1) {
        let value = |key: &str| section.lines().filter_map(|line| line.split_once('=')).find(|(name, _)| name.trim() == key).map(|(_, value)| value.trim());
        let (Some(path), Some(url)) = (value("path"), value("url")) else { continue };
        let folder = Path::new(path);
        if path.is_empty() || !folder.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
            return Err(format!("the submodule {path} is outside the repository"));
        }
        let address = url.trim_end_matches('/').trim_end_matches(".git");
        let named = address
            .strip_prefix("https://github.com/")
            .or_else(|| address.strip_prefix("git@github.com:"))
            .or_else(|| address.strip_prefix("ssh://git@github.com/"))
            .map(str::to_owned)
            // A sibling of this repository.
            .or_else(|| address.strip_prefix("../").filter(|rest| !rest.contains('/')).map(|repo| format!("{owner}/{repo}")));
        let plain = |part: &str| !part.is_empty() && part != "." && part != ".." && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        match named.as_deref().and_then(|name| name.split_once('/')).filter(|(owner, repo)| plain(owner) && plain(repo)) {
            Some((owner, repo)) => found.push(Submodule { path: folder.to_path_buf(), owner: owner.into(), repo: repo.into() }),
            None => return Err(format!("the submodule {path} is at {url}, which is not on GitHub")),
        }
    }
    Ok(found)
}

/// Unpacks a `.tar.gz` into the new folder `to`, without the one folder its
/// content may be in.
async fn unpack(archive: PathBuf, to: PathBuf) -> Result<(), SourceError> {
    tokio::task::spawn_blocking(move || -> Result<(), SourceError> {
        let raw = to.with_file_name(random_hex());
        fs::create_dir_all(&raw)?;
        let result = archive::unpack_tar_gz(&archive, &raw).map_err(SourceError::from).and_then(|()| {
            let entries: Vec<_> = fs::read_dir(&raw)?.collect::<Result<_, _>>()?;
            let top = match entries.as_slice() {
                [only] if only.file_type()?.is_dir() => only.path(),
                _ => raw.clone(),
            };
            // An empty folder is what a repository without its submodule has there.
            match fs::remove_dir(&to) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
            fs::create_dir_all(to.parent().expect("a folder's parent"))?;
            fs::rename(top, &to)?;
            Ok(())
        });
        let _ = fs::remove_dir_all(&raw);
        result
    })
    .await
    .map_err(io::Error::other)?
}

/// The top of the repository `folder` is in, else `folder`.
fn repository_of(folder: &Path) -> PathBuf {
    folder.ancestors().find(|at| at.join(".git").exists()).unwrap_or(folder).to_path_buf()
}

/// `<owner>/<repo>` at `reference`, unpacked at `to`.
pub async fn fetch_repository(hosts: &Hosts, owner: &str, repo: &str, reference: &str, to: &Path) -> Result<(), SourceError> {
    let archive = to.with_file_name(format!("{}.tar.gz", random_hex()));
    fs::create_dir_all(archive.parent().expect("a folder's parent"))?;
    let fetched = download(&client(hosts)?, &format!("{}/{owner}/{repo}/tar.gz/{reference}", hosts.github), &archive).await;
    let result = match fetched {
        Ok(_) => unpack(archive.clone(), to.to_path_buf()).await,
        Err(error) => Err(error),
    };
    let _ = fs::remove_file(&archive);
    result
}

/// The commit `<owner>/<repo>` at `reference` has for the submodule at `path`.
pub async fn submodule_commit(hosts: &Hosts, owner: &str, repo: &str, reference: &str, path: &Path) -> Result<String, SourceError> {
    let url = format!("{}/repos/{owner}/{repo}/contents/{}?ref={}", hosts.github_api, path.display(), reference.replace('/', "%2F"));
    let text = get(&client(hosts)?, &url).await?.text().await.map_err(|error| SourceError::Fetch(format!("{url}: {error}")))?;
    let entry: serde_json::Value = serde_json::from_str(&text).map_err(|error| SourceError::Fetch(format!("{url} is not what GitHub answers: {error}")))?;
    entry["sha"]
        .as_str()
        .filter(|sha| entry["type"] == "submodule" && sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .ok_or_else(|| SourceError::Fetch(format!("GitHub names no commit for the submodule {} of {owner}/{repo}", path.display())))
}

impl Source {
    /// The source's whole tree, written at the new folder `to`. `provided`
    /// says which submodules the caller brings: they are left out.
    pub async fn fetch_tree(&self, home: &Path, hosts: &Hosts, to: &Path, provided: &(dyn Fn(&Submodule) -> bool + Sync)) -> Result<Tree, SourceError> {
        let whole = |folder: PathBuf| Tree { root: to.to_path_buf(), folder };
        match self {
            Source::Path(path) if path.is_dir() => {
                let path = fs::canonicalize(path)?;
                let root = repository_of(&path);
                let folder = path.strip_prefix(&root).expect("a folder in its repository").to_path_buf();
                let brought: Vec<PathBuf> = match fs::read_to_string(root.join(".gitmodules")) {
                    Ok(text) => submodules(&text, "").unwrap_or_default().into_iter().filter(|module| provided(module)).map(|module| module.path).collect(),
                    Err(_) => Vec::new(),
                };
                fs::create_dir_all(to)?;
                let destination = fs::canonicalize(to)?;
                tokio::task::spawn_blocking(move || {
                    archive::copy_where(&root, &destination, &|rel| {
                        // The home of a Hub may lie in the repository, as in a test.
                        !destination.starts_with(root.join(rel))
                            && !brought.iter().any(|path| rel == path)
                            && !rel.file_name().is_some_and(|name| MADE.iter().any(|made| name == *made))
                            && !root.join(rel).join("CACHEDIR.TAG").exists()
                    })
                })
                .await
                .map_err(io::Error::other)??;
                Ok(whole(folder))
            }
            Source::GitHub { owner, repo, folder, reference } => {
                fetch_repository(hosts, owner, repo, reference, to).await?;
                if let Ok(text) = fs::read_to_string(to.join(".gitmodules")) {
                    for module in submodules(&text, owner).map_err(SourceError::Fetch)? {
                        if provided(&module) {
                            continue;
                        }
                        let commit = submodule_commit(hosts, owner, repo, reference, &module.path).await?;
                        fetch_repository(hosts, &module.owner, &module.repo, &commit, &to.join(&module.path)).await?;
                    }
                }
                let folder = PathBuf::from(folder.as_deref().unwrap_or_default());
                if !to.join(&folder).is_dir() {
                    return Err(SourceError::NoFolder(format!("github:{owner}/{repo}#{reference}"), folder.display().to_string()));
                }
                Ok(whole(folder))
            }
            _ => {
                let fetched = self.fetch(home, hosts).await?;
                unpack(fetched.path().to_path_buf(), to.to_path_buf()).await?;
                Ok(whole(PathBuf::new()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submodules_are_read_from_gitmodules() {
        let text = "[submodule \"a\"]\n\tpath = vendor/a\n\turl = https://github.com/someone/a.git\n[submodule \"b\"]\n\turl = ../b\n\tpath = b\n[submodule \"c\"]\n\tpath = c\n\turl = git@github.com:x/c.git\n";
        let named: Vec<_> = submodules(text, "me").unwrap().into_iter().map(|m| format!("{}={}/{}", m.path.display(), m.owner, m.repo)).collect();
        assert_eq!(named, ["vendor/a=someone/a", "b=me/b", "c=x/c"]);
        assert!(submodules("[submodule \"a\"]\npath = ../a\nurl = https://github.com/x/y", "me").unwrap_err().contains("outside"));
        assert!(submodules("[submodule \"a\"]\npath = a\nurl = https://example.com/x/y", "me").unwrap_err().contains("not on GitHub"));
        assert!(submodules("[submodule \"a\"]\npath = a\nurl = https://github.com/../y", "me").is_err());
    }
}
