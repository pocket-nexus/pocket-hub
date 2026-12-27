//! `https://companion.pocket/<name>/…`: the services this computer runs.
//!
//! An applet reaches a service by a fixed address, whatever its own id, so
//! one service (a key-value store, a sign-in, a media library) can serve
//! several applets (docs/SERVICE-PROTOCOL.md §6). The request arrives over
//! `net.http` like any other; Hub sends it to the Unix socket the service
//! answers HTTP on instead of the internet.
//!
//! - **The path after the name is the service's.** `https://companion.pocket/lody/sync?rev=3`
//!   reaches the service named `lody` as `GET /sync?rev=3`.
//! - **Hub says who asks**: `pocket-applet` and `pocket-device` are Hub's own,
//!   from the device's runtime and the link's handshake. A `pocket-…` header of
//!   the applet is dropped.
//! - **A service answers, it does not redirect**, and a public server cannot
//!   redirect an applet's request to a service.

use std::any::Any;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use pocket_hub_core::BoxFuture;
use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::io::{AsyncRead, ReadBuf};

use crate::clients::Clients;
use crate::fetch::{Opened, forwarded, reader};
use crate::head::response_headers;
use crate::request::NetRequest;
use crate::{NetConfig, NetError, codes};

/// The host of every service's address.
pub const SERVICE_HOST: &str = "companion.pocket";

/// Header names only Hub writes.
const OWN_HEADERS: &str = "pocket-";
pub const APPLET_HEADER: &str = "pocket-applet";
pub const DEVICE_HEADER: &str = "pocket-device";

/// Where a running service answers HTTP.
pub struct ServiceAddress {
    /// The Unix socket of the running process, a new path at every start.
    pub socket: PathBuf,
    /// Held until the response is read to its end: a service with a request
    /// open is not idle.
    pub lease: Box<dyn Any + Send + Sync>,
}

/// Why a service cannot be reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    /// No installed service has this name.
    Unknown,
    /// It is installed and did not start.
    NotRunning(String),
}

/// The services of this computer by the name in their address.
pub trait Services: Send + Sync + 'static {
    /// Starts the service named `name` when it does not run.
    fn reach(&self, name: &str) -> BoxFuture<'static, Result<ServiceAddress, ServiceError>>;
}

pub(crate) fn is_service(url: &Url) -> bool {
    url.host_str().is_some_and(|host| host.eq_ignore_ascii_case(SERVICE_HOST))
}

/// The service's name and the URL it sees.
fn split(url: &Url) -> Option<(String, Url)> {
    let (name, rest) = url.path().strip_prefix('/')?.split_once('/').unwrap_or((url.path().strip_prefix('/')?, ""));
    if name.is_empty() {
        return None;
    }
    let name = name.to_owned();
    let mut inner = Url::parse(&format!("http://{SERVICE_HOST}/")).expect("a constant URL");
    inner.set_path(&format!("/{rest}"));
    inner.set_query(url.query());
    Some((name, inner))
}

pub(crate) async fn open(config: &NetConfig, clients: &Clients, device: &str, request: &NetRequest, body: Bytes) -> Result<Opened, NetError> {
    let unknown = |name: &str| NetError::new(codes::UNAVAILABLE, format!("this Hub has no service named {name:?}"));
    let (name, url) = split(&request.url).ok_or_else(|| NetError::new(codes::INVALID_REQUEST, format!("https://{SERVICE_HOST}/ names no service")))?;
    let services = config.services.as_ref().ok_or_else(|| unknown(&name))?;
    let address = services.reach(&name).await.map_err(|error| match error {
        ServiceError::Unknown => unknown(&name),
        ServiceError::NotRunning(why) => NetError::new(codes::UNAVAILABLE, format!("the service {name} is not running: {why}")),
    })?;

    let mut headers = HeaderMap::new();
    let bad = |name: &str| NetError::new(codes::INVALID_REQUEST, format!("the header {name} is not one HTTP can carry"));
    for (name, value) in request.headers.iter().filter(|(name, _)| forwarded(name) && !name.starts_with(OWN_HEADERS)) {
        headers.append(HeaderName::from_bytes(name.as_bytes()).map_err(|_| bad(name))?, HeaderValue::from_str(value).map_err(|_| bad(name))?);
    }
    headers.insert(APPLET_HEADER, HeaderValue::from_str(&request.app).map_err(|_| bad(APPLET_HEADER))?);
    headers.insert(DEVICE_HEADER, HeaderValue::from_str(device).map_err(|_| bad(DEVICE_HEADER))?);

    let client = clients.service(config, &request.app, &address.socket)?;
    let method = reqwest::Method::from_bytes(request.method.as_bytes()).expect("one of NET_METHODS");
    let mut builder = client.request(method, url).headers(headers);
    if request.method != "GET" && request.method != "HEAD" {
        builder = builder.body(body);
    }
    let response = builder.send().await.map_err(|error| {
        let error = crate::fetch::map_error(&error);
        NetError::new(if error.code == codes::CONNECT { codes::UNAVAILABLE } else { &error.code }, format!("the service {name} did not answer: {}", error.message))
    })?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) && status != 304 {
        return Err(NetError::new(codes::REDIRECT, format!("the service {name} answered with a redirect, which an applet's request does not follow")));
    }
    let headers = response_headers(response.headers(), false);
    let none = request.method == "HEAD" || status == 204 || status == 304 || status < 200;
    let body = (!none).then(|| Box::new(Leased { body: reader(response, None), _lease: address.lease }) as Box<dyn AsyncRead + Send + Unpin>);
    // The applet reads the address it asked for.
    Ok(Opened { status, url: request.url.clone(), headers, body })
}

/// A response body that keeps its service in use.
struct Leased {
    body: Box<dyn AsyncRead + Send + Unpin>,
    _lease: Box<dyn Any + Send + Sync>,
}

impl AsyncRead for Leased {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.body).poll_read(cx, buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_sees_the_path_after_its_name() {
        let at = |text: &str| split(&Url::parse(text).unwrap()).map(|(name, url)| (name, url.to_string()));
        assert_eq!(at("https://companion.pocket/lody/sync?rev=3&x"), Some(("lody".into(), "http://companion.pocket/sync?rev=3&x".into())));
        assert_eq!(at("https://companion.pocket/lody"), Some(("lody".into(), "http://companion.pocket/".into())));
        assert_eq!(at("https://companion.pocket/lody/a/%2Fb/"), Some(("lody".into(), "http://companion.pocket/a/%2Fb/".into())));
        assert_eq!(at("https://companion.pocket/lody//etc"), Some(("lody".into(), "http://companion.pocket//etc".into())));
        assert_eq!(at("https://companion.pocket/"), None);
    }
}
