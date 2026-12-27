//! Where a service package comes from (§1): a folder or `.tar.gz` on this
//! computer, a package on npm, a GitHub repository, or a `.tar.gz` at an
//! `https` address.
//!
//! ```text
//! /Users/me/weather                          a folder, or a .tar.gz
//! npm:@someone/weather-service               the latest version; @1.2.3 or a tag picks another
//! github:someone/pocket-weather/service#v2   the folder `service` of a repository, at a tag, branch or commit
//! https://example.com/weather.tar.gz
//! ```
//!
//! npm's registry states the SHA-512 of a package and Hub checks it. The other
//! two are what the address answers over TLS.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use sha2::{Digest, Sha512};

use crate::archive::{self, ArchiveError};
use crate::util::{private_dir, random_hex};

const USER_AGENT: &str = "pocket-hub";
/// An archive as downloaded; its content has the limits of `archive`.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// What npm's registry says of one version.
const MAX_METADATA: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Path(PathBuf),
    Npm { name: String, version: String },
    GitHub { owner: String, repo: String, folder: Option<String>, reference: String },
    Url(reqwest::Url),
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("{0}: a package is an absolute path, npm:<name>[@<version>], github:<owner>/<repo>[/<folder>][#<ref>] or https://….tar.gz")]
    Unknown(String),
    #[error("{0}")]
    Fetch(String),
    #[error("the package from {0} is not the one npm lists: its SHA-512 differs")]
    Integrity(String),
    #[error("the package: {0}")]
    Archive(#[from] ArchiveError),
    #[error("{0} has no folder {1}")]
    NoFolder(String, String),
    #[error("fetching the package: {0}")]
    Io(#[from] io::Error),
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Path(path) => write!(f, "{}", path.display()),
            Source::Npm { name, version } => write!(f, "npm:{name}@{version}"),
            Source::GitHub { owner, repo, folder, reference } => {
                write!(f, "github:{owner}/{repo}")?;
                if let Some(folder) = folder {
                    write!(f, "/{folder}")?;
                }
                write!(f, "#{reference}")
            }
            Source::Url(url) => write!(f, "{url}"),
        }
    }
}

/// A name in an address: no separator, no `..`, nothing a URL would read as
/// more than one path segment.
fn plain(part: &str) -> bool {
    !part.is_empty() && part.len() <= 214 && part != "." && part != ".." && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~'))
}

impl std::str::FromStr for Source {
    type Err = SourceError;

    fn from_str(text: &str) -> Result<Self, SourceError> {
        let unknown = || SourceError::Unknown(text.to_owned());
        if let Some(spec) = text.strip_prefix("npm:") {
            // The first `@` of `@scope/name` belongs to the name.
            let at = spec.char_indices().skip(1).find(|(_, c)| *c == '@').map(|(at, _)| at);
            let (name, version) = at.map_or((spec, "latest"), |at| (&spec[..at], &spec[at + 1..]));
            let named = match name.strip_prefix('@').and_then(|scoped| scoped.split_once('/')) {
                Some((scope, name)) => plain(scope) && plain(name),
                None => plain(name),
            };
            let version_ok = !version.is_empty() && version.len() <= 64 && version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
            return if named && version_ok { Ok(Source::Npm { name: name.into(), version: version.into() }) } else { Err(unknown()) };
        }
        if let Some(spec) = text.strip_prefix("github:") {
            let (path, reference) = spec.split_once('#').unwrap_or((spec, "HEAD"));
            let mut parts = path.trim_end_matches('/').splitn(3, '/');
            let (owner, repo, folder) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next());
            let reference_ok = !reference.is_empty() && reference.split('/').all(plain);
            if !plain(owner) || !plain(repo) || !reference_ok || folder.is_some_and(|folder| !inside(folder)) {
                return Err(unknown());
            }
            return Ok(Source::GitHub { owner: owner.into(), repo: repo.into(), folder: folder.map(str::to_owned), reference: reference.into() });
        }
        if text.starts_with("https://") {
            let url = reqwest::Url::parse(text).map_err(|_| unknown())?;
            let archive = url.path().ends_with(".tar.gz") || url.path().ends_with(".tgz");
            return if archive { Ok(Source::Url(url)) } else { Err(unknown()) };
        }
        let path = Path::new(text);
        if path.is_absolute() { Ok(Source::Path(path.to_path_buf())) } else { Err(unknown()) }
    }
}

/// A relative path that stays where it starts.
fn inside(folder: &str) -> bool {
    !folder.is_empty() && !folder.contains('\\') && Path::new(folder).components().all(|part| matches!(part, Component::Normal(_)))
}

/// A package on this computer's disk; one Hub downloaded goes with this value.
pub struct Fetched {
    path: PathBuf,
    folder: Option<PathBuf>,
}

impl Fetched {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Fetched {
    fn drop(&mut self) {
        if let Some(folder) = &self.folder {
            let _ = fs::remove_dir_all(folder);
        }
    }
}

/// Where the two hosts are; a test gives its own.
#[derive(Debug, Clone)]
pub struct Hosts {
    pub npm: String,
    /// The archives of GitHub's repositories.
    pub github: String,
    /// GitHub's API, which names the commit of a submodule.
    pub github_api: String,
}

impl Default for Hosts {
    fn default() -> Self {
        Self { npm: "https://registry.npmjs.org".into(), github: "https://codeload.github.com".into(), github_api: "https://api.github.com".into() }
    }
}

impl Source {
    /// Whether the package is fetched from another computer.
    pub fn is_remote(&self) -> bool {
        !matches!(self, Source::Path(_))
    }

    /// The package as a folder or `.tar.gz` `Registry::install` takes, a
    /// downloaded one below `<home>/cache/packages`.
    pub async fn fetch(&self, home: &Path, hosts: &Hosts) -> Result<Fetched, SourceError> {
        if let Source::Path(path) = self {
            return Ok(Fetched { path: path.clone(), folder: None });
        }
        let folder = home.join("cache").join("packages").join(random_hex());
        fs::create_dir_all(&folder)?;
        private_dir(&folder)?;
        let mut fetched = Fetched { path: folder.join("package.tar.gz"), folder: Some(folder.clone()) };
        let client = client(hosts)?;
        match self {
            Source::Path(_) => unreachable!("returned above"),
            Source::Url(url) => {
                download(&client, url.as_str(), &fetched.path).await?;
            }
            Source::Npm { name, version } => {
                // A scoped name is one segment of the registry's path.
                let at = format!("{}/{}/{version}", hosts.npm, name.replace('/', "%2F"));
                let (tarball, integrity) = npm_version(&client, &at, self).await?;
                let sum = download(&client, &tarball, &fetched.path).await?;
                if base64::engine::general_purpose::STANDARD.encode(sum) != integrity {
                    return Err(SourceError::Integrity(self.to_string()));
                }
            }
            Source::GitHub { owner, repo, folder: inner, reference } => {
                download(&client, &format!("{}/{owner}/{repo}/tar.gz/{reference}", hosts.github), &fetched.path).await?;
                if let Some(inner) = inner {
                    let (archive, unpacked) = (fetched.path.clone(), folder.join("unpacked"));
                    fs::create_dir(&unpacked)?;
                    let root = unpacked.clone();
                    tokio::task::spawn_blocking(move || archive::unpack_tar_gz(&archive, &root)).await.map_err(io::Error::other)??;
                    let top = fs::read_dir(&unpacked)?.flatten().map(|entry| entry.path()).find(|path| path.is_dir());
                    fetched.path = top
                        .map(|top| top.join(inner))
                        .filter(|path| path.is_dir())
                        .ok_or_else(|| SourceError::NoFolder(format!("github:{owner}/{repo}#{reference}"), inner.clone()))?;
                }
            }
        }
        Ok(fetched)
    }
}

pub(crate) fn client(hosts: &Hosts) -> Result<reqwest::Client, SourceError> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .https_only(hosts.npm.starts_with("https:"))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|error| SourceError::Fetch(error.to_string()))
}

pub(crate) async fn get(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, SourceError> {
    let response = client.get(url).send().await.map_err(|error| SourceError::Fetch(format!("{url} cannot be reached: {error}")))?;
    let status = response.status();
    if matches!(status.as_u16(), 403 | 429) && response.headers().get("x-ratelimit-remaining").is_some_and(|left| left == "0") {
        return Err(SourceError::Fetch("GitHub answers this network no more questions for now, because it asked too many; try again in an hour".into()));
    }
    if !status.is_success() {
        return Err(SourceError::Fetch(format!("{url} answered {status}")));
    }
    Ok(response)
}

/// The archive of one version and its SHA-512 in base64.
async fn npm_version(client: &reqwest::Client, url: &str, source: &Source) -> Result<(String, String), SourceError> {
    let mut response = get(client, url).await?;
    let mut text = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| SourceError::Fetch(format!("{url}: {error}")))? {
        text.extend_from_slice(&chunk);
        if text.len() > MAX_METADATA {
            return Err(SourceError::Fetch(format!("{url} is too large")));
        }
    }
    let value: serde_json::Value = serde_json::from_slice(&text).map_err(|error| SourceError::Fetch(format!("{url} is not what a registry answers: {error}")))?;
    let field = |name: &str| value["dist"][name].as_str();
    let integrity = field("integrity").and_then(|list| list.split_whitespace().find_map(|one| one.strip_prefix("sha512-")));
    match (field("tarball"), integrity) {
        (Some(tarball), Some(integrity)) => Ok((tarball.to_owned(), integrity.to_owned())),
        _ => Err(SourceError::Fetch(format!("npm lists no archive with a SHA-512 for {source}"))),
    }
}

/// Streams `url` into the file `to`; the SHA-512 of what was written.
pub(crate) async fn download(client: &reqwest::Client, url: &str, to: &Path) -> Result<Vec<u8>, SourceError> {
    let mut response = get(client, url).await?;
    let mut file = fs::File::create(to)?;
    let mut hash = Sha512::new();
    let mut done = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(|error| SourceError::Fetch(format!("{url}: {error}")))? {
        done += chunk.len() as u64;
        if done > MAX_BYTES {
            return Err(SourceError::Fetch(format!("{url} is over {} MiB", MAX_BYTES / 1024 / 1024)));
        }
        hash.update(&chunk);
        file.write_all(&chunk)?;
    }
    Ok(hash.finalize().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_is_read_and_written() {
        for (text, wanted) in [
            ("/a/b", "/a/b"),
            ("npm:weather", "npm:weather@latest"),
            ("npm:@pocket/weather", "npm:@pocket/weather@latest"),
            ("npm:@pocket/weather@1.2.3-beta.1", "npm:@pocket/weather@1.2.3-beta.1"),
            ("github:someone/weather", "github:someone/weather#HEAD"),
            ("github:someone/weather/services/one#feat/x", "github:someone/weather/services/one#feat/x"),
            ("https://example.com/a.tar.gz?x=1", "https://example.com/a.tar.gz?x=1"),
        ] {
            assert_eq!(text.parse::<Source>().unwrap().to_string(), wanted);
        }
        for bad in ["", "weather", "./weather", "npm:", "npm:@pocket", "npm:../x", "npm:a@", "npm:a/b", "github:x", "github:x/y/../z", "github:x/y#", "github:x/y#../z", "http://example.com/a.tgz", "https://example.com/a.zip", "ftp://x/a.tgz"] {
            assert!(matches!(bad.parse::<Source>(), Err(SourceError::Unknown(_))), "{bad}");
        }
    }
}
