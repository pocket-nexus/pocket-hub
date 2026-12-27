//! Fetching a service package from npm's registry and from GitHub, each laid
//! out as a folder a small server serves.

mod common;

use std::collections::HashMap;
use std::path::Path;

use base64::Engine;
use common::temp_home;
use pocket_hub_services::{Hosts, Source, SourceError, Submodule, Tree};
use sha2::{Digest, Sha512};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A `.tar.gz` of `files`, as npm and GitHub make one: all below one folder.
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    for (name, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, name, text.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// Answers each path with its body and anything else with 404. `{base}` in a
/// text body becomes the server's address.
async fn serve(files: Vec<(&str, Vec<u8>)>) -> Hosts {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files: HashMap<String, Vec<u8>> = files
        .into_iter()
        .map(|(path, body)| {
            let body = String::from_utf8(body.clone()).map_or(body, |text| text.replace("{base}", &base).into_bytes());
            (path.to_owned(), body)
        })
        .collect();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
            }
            let line = String::from_utf8_lossy(&request).lines().next().unwrap_or("").to_owned();
            let (status, body) = match files.get(line.split(' ').nth(1).unwrap_or("")) {
                Some(body) => ("200 OK", body.clone()),
                None => ("404 Not Found", Vec::new()),
            };
            stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        }
    });
    Hosts { npm: base.clone(), github: base.clone(), github_api: base }
}

fn version(tarball: &str, of: &[u8]) -> Vec<u8> {
    let sum = base64::engine::general_purpose::STANDARD.encode(Sha512::digest(of));
    serde_json::json!({"dist": {"tarball": format!("{{base}}{tarball}"), "integrity": format!("sha512-{sum}")}}).to_string().into_bytes()
}

fn left(home: &Path) -> usize {
    std::fs::read_dir(home.join("cache/packages")).map_or(0, |entries| entries.count())
}

#[tokio::test]
async fn npm_packages_are_checked_against_the_registry() {
    let home = temp_home();
    let package = archive(&[("package/pocket.service.json", "{}")]);
    let hosts = serve(vec![
        ("/@pocket%2Fweather/latest", version("/weather.tgz", &package)),
        ("/changed/1.0.0", version("/weather.tgz", b"another archive")),
        ("/old/latest", br#"{"dist": {"tarball": "{base}/weather.tgz", "shasum": "00"}}"#.to_vec()),
        ("/weather.tgz", package.clone()),
    ])
    .await;

    let fetched = "npm:@pocket/weather".parse::<Source>().unwrap().fetch(home.path(), &hosts).await.unwrap();
    assert_eq!(std::fs::read(fetched.path()).unwrap(), package);
    assert_eq!(left(home.path()), 1);
    drop(fetched);
    assert_eq!(left(home.path()), 0, "a downloaded package goes once it is installed");

    let refused = |text: &'static str| {
        let (home, hosts) = (home.path().to_owned(), hosts.clone());
        async move { text.parse::<Source>().unwrap().fetch(&home, &hosts).await.err().unwrap() }
    };
    assert!(matches!(refused("npm:changed@1.0.0").await, SourceError::Integrity(_)));
    let old = refused("npm:old").await.to_string();
    assert!(old.contains("npm lists no archive with a SHA-512 for npm:old@latest"), "{old}");
    let none = refused("npm:none").await.to_string();
    assert!(none.ends_with("/none/latest answered 404 Not Found"), "{none}");
    assert_eq!(left(home.path()), 0);
}

#[tokio::test]
async fn a_repository_gives_one_of_its_folders() {
    let home = temp_home();
    let repository = archive(&[("pocket-weather-1a2b/README.md", "Weather"), ("pocket-weather-1a2b/services/one/pocket.service.json", "{\"id\":\"one\"}")]);
    let hosts = serve(vec![("/someone/pocket-weather/tar.gz/HEAD", repository.clone()), ("/someone/pocket-weather/tar.gz/feat/x", repository.clone())]).await;

    let whole = "github:someone/pocket-weather".parse::<Source>().unwrap().fetch(home.path(), &hosts).await.unwrap();
    assert_eq!(std::fs::read(whole.path()).unwrap(), repository);
    let folder = "github:someone/pocket-weather/services/one#feat/x".parse::<Source>().unwrap().fetch(home.path(), &hosts).await.unwrap();
    assert_eq!(std::fs::read_to_string(folder.path().join("pocket.service.json")).unwrap(), "{\"id\":\"one\"}");
    let none = "github:someone/pocket-weather/services/two".parse::<Source>().unwrap().fetch(home.path(), &hosts).await.err().unwrap();
    assert_eq!(none.to_string(), "github:someone/pocket-weather#HEAD has no folder services/two");
}

#[tokio::test]
async fn a_tree_is_the_repository_with_its_submodules() {
    let home = temp_home();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let modules = "[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = ../lib.git\n[submodule \"shell\"]\n\tpath = vendor/shell\n\turl = https://github.com/pocket-nexus/pocket-shell.git\n";
    let hosts = serve(vec![
        ("/me/applets/tar.gz/v2", archive(&[("applets-2/.gitmodules", modules), ("applets-2/hello/pocket.app.json", "{}"), ("applets-2/lib.ts", "1")])),
        ("/repos/me/applets/contents/vendor/lib?ref=v2", format!("{{\"type\":\"submodule\",\"sha\":\"{commit}\"}}").into_bytes()),
        ("/me/lib/tar.gz/0123456789abcdef0123456789abcdef01234567", archive(&[("lib-0123/index.ts", "2")])),
    ])
    .await;
    let to = home.path().join("tree");
    let source: Source = "github:me/applets/hello#v2".parse().unwrap();
    let tree = source.fetch_tree(home.path(), &hosts, &to, &|module: &Submodule| module.repo == "pocket-shell").await.unwrap();
    assert_eq!(tree, Tree { root: to.clone(), folder: "hello".into() });
    assert!(to.join("hello/pocket.app.json").is_file() && to.join("lib.ts").is_file());
    assert_eq!(std::fs::read_to_string(to.join("vendor/lib/index.ts")).unwrap(), "2");
    assert!(!to.join("vendor/shell").exists(), "the caller brings it");

    // A folder the repository does not have, and a submodule GitHub names no commit for.
    let missing = "github:me/applets/bye#v2".parse::<Source>().unwrap().fetch_tree(home.path(), &hosts, &home.path().join("a"), &|_| true).await;
    assert!(matches!(missing, Err(SourceError::NoFolder(_, folder)) if folder == "bye"));
    let unknown = source.fetch_tree(home.path(), &hosts, &home.path().join("b"), &|_| false).await;
    assert!(matches!(unknown, Err(SourceError::Fetch(text)) if text.contains("vendor/shell")));
}

#[tokio::test]
async fn a_tree_from_a_folder_is_its_repository_without_what_tools_made() {
    let home = temp_home();
    let repository = home.path().join("repository");
    let write = |name: &str| {
        let path = repository.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    };
    for name in [".git/HEAD", "hello/main.tsx", "lib/net.ts", "node_modules/x/index.js", "hello/node_modules/x/index.js", "crate/target/CACHEDIR.TAG", "crate/target/x.o", "hello/target/a.ts", "vendor/shell/a.ts"] {
        write(name);
    }
    std::fs::write(repository.join(".gitmodules"), "[submodule \"shell\"]\n\tpath = vendor/shell\n\turl = https://github.com/pocket-nexus/pocket-shell\n").unwrap();
    // The Hub's home inside the repository does not copy itself.
    let to = repository.join("home/tree");
    let source = Source::Path(repository.join("hello"));
    let tree = source.fetch_tree(home.path(), &Hosts::default(), &to, &|_| true).await.unwrap();
    assert_eq!(tree.folder, Path::new("hello"));
    for (name, there) in [("hello/main.tsx", true), ("lib/net.ts", true), ("hello/target/a.ts", true), (".git", false), ("node_modules", false), ("hello/node_modules", false), ("crate/target", false), ("vendor/shell", false), ("home/tree", false)] {
        assert_eq!(to.join(name).exists(), there, "{name}");
    }
}
