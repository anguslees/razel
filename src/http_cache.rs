//! Downloads over HTTP.
//!
//! Everything that razel reads from an HTTP server goes through an [`HttpCache`], so that there
//! is one place to cache downloads. [`Uncached`] is a placeholder for that cache: it downloads
//! each file every time it is asked for.

use anyhow::Context;
use bytes::Bytes;
use futures::FutureExt;
use futures::future::BoxFuture;
use http::header::{LOCATION, USER_AGENT};
use http::{Request, StatusCode, Uri};
use http_body_util::{BodyExt, Empty};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use std::time::Duration;
use tokio::sync::{OnceCell, Semaphore};

/// Files that are at HTTP URLs.
pub(crate) trait HttpCache: Send + Sync + std::fmt::Debug {
    /// The file at the `http` or `https` URL, or `None` if its server has no such file.
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, anyhow::Result<Option<Bytes>>>;
}

/// How many downloads run at once. More wait their turn, so that a burst of them doesn't open
/// a connection each before the first connection can be shared.
const CONCURRENT_DOWNLOADS: usize = 16;

/// How many redirects one download follows.
const MAX_REDIRECTS: usize = 10;

/// How many times one request is sent, if the earlier attempts fail in a way that may not last.
const ATTEMPTS: u32 = 3;

/// How long the first retry waits. Each later one waits twice as long as the one before.
const RETRY_DELAY: Duration = Duration::from_millis(200);

/// How long one attempt may take, including reading the response.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);

type HttpClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// An [`HttpCache`] that caches nothing: each file is downloaded every time.
///
/// It doesn't use HTTP proxies.
#[derive(Debug)]
pub(crate) struct Uncached {
    /// Made for the first download, as reading the system's root certificates takes a while.
    client: OnceCell<HttpClient>,
    downloads: Semaphore,
    retry_delay: Duration,
}

impl Uncached {
    pub(crate) fn new() -> Self {
        Self {
            client: OnceCell::new(),
            downloads: Semaphore::new(CONCURRENT_DOWNLOADS),
            retry_delay: RETRY_DELAY,
        }
    }

    async fn client(&self) -> anyhow::Result<&HttpClient> {
        self.client
            .get_or_try_init(|| async {
                let connector = tokio::task::spawn_blocking(connector).await??;
                Ok(Client::builder(TokioExecutor::new()).build(connector))
            })
            .await
    }

    async fn download(&self, url: &str) -> anyhow::Result<Option<Bytes>> {
        let mut uri: Uri = url.parse().context("invalid URL")?;
        let _permit = self.downloads.acquire().await?;
        let client = self.client().await?;
        for _ in 0..=MAX_REDIRECTS {
            let (status, location, body) = self.request(client, &uri).await?;
            if status.is_redirection()
                && let Some(location) = location
            {
                uri = redirected(&uri, &location)
                    .with_context(|| format!("invalid redirect to `{location}`"))?;
                continue;
            }
            return match status {
                StatusCode::OK => Ok(Some(body)),
                StatusCode::NOT_FOUND => Ok(None),
                status => Err(anyhow::anyhow!("the server responded with {status}")),
            };
        }
        anyhow::bail!("too many redirects")
    }

    /// Sends a GET request, again if it fails in a way that may not last.
    async fn request(
        &self,
        client: &HttpClient,
        uri: &Uri,
    ) -> anyhow::Result<(StatusCode, Option<String>, Bytes)> {
        let mut delay = self.retry_delay;
        let mut attempt = 1;
        loop {
            let result = tokio::time::timeout(ATTEMPT_TIMEOUT, request_once(client, uri))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
            let retry = match &result {
                Ok((status, _, _)) => {
                    status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS
                }
                Err(_) => true,
            };
            if !retry || attempt == ATTEMPTS {
                return result;
            }
            tokio::time::sleep(delay).await;
            delay *= 2;
            attempt += 1;
        }
    }
}

/// Connects to HTTP servers, with TLS for `https` URLs.
///
/// Like razel's gRPC client (see `rbe::client`), the cryptography of its TLS is [Graviola]'s,
/// which is written in Rust, so that razel builds with only a Rust toolchain. It is given to
/// rustls here, rather than taken from the process, so that whichever client connects first
/// doesn't matter.
///
/// [Graviola]: https://github.com/ctz/graviola
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn connector() -> anyhow::Result<HttpsConnector<HttpConnector>> {
    let builder = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(rustls_graviola::default_provider())
        .context("failed to read the system's root certificates")?;
    Ok(builder.https_or_http().enable_all_versions().build())
}

/// Graviola, razel's cryptography for TLS, supports only x86-64 and AArch64.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn connector() -> anyhow::Result<HttpsConnector<HttpConnector>> {
    anyhow::bail!("razel downloads over HTTP only on x86-64 and AArch64")
}

async fn request_once(
    client: &HttpClient,
    uri: &Uri,
) -> anyhow::Result<(StatusCode, Option<String>, Bytes)> {
    let request = Request::get(uri)
        .header(USER_AGENT, concat!("razel/", env!("CARGO_PKG_VERSION")))
        .body(Empty::new())?;
    let response = client.request(request).await?;
    let status = response.status();
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|location| location.to_str().ok())
        .map(str::to_owned);
    let body = response.into_body().collect().await?.to_bytes();
    Ok((status, location, body))
}

/// Where a response from `uri` redirects to, given its `Location` header.
fn redirected(uri: &Uri, location: &str) -> anyhow::Result<Uri> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.parse()?);
    }
    let scheme = uri.scheme_str().unwrap_or("http");
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("{scheme}://{rest}").parse()?);
    }
    let authority = uri.authority().map_or("", |authority| authority.as_str());
    if location.starts_with('/') {
        return Ok(format!("{scheme}://{authority}{location}").parse()?);
    }
    // Relative to the directory of the redirecting file.
    let directory = uri
        .path()
        .rsplit_once('/')
        .map_or("", |(directory, _)| directory);
    Ok(format!("{scheme}://{authority}{directory}/{location}").parse()?)
}

impl HttpCache for Uncached {
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, anyhow::Result<Option<Bytes>>> {
        async move {
            self.download(url)
                .await
                .with_context(|| format!("failed to download {url}"))
        }
        .boxed()
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// An [`HttpCache`] of files that tests give it, which records what is asked for.
    #[derive(Debug, Default)]
    pub(crate) struct FakeHttp {
        files: HashMap<String, Bytes>,
        requests: Mutex<Vec<String>>,
    }

    impl FakeHttp {
        pub(crate) fn new<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
            Self {
                files: files
                    .into_iter()
                    .map(|(url, body)| (url.to_owned(), Bytes::copy_from_slice(body.as_bytes())))
                    .collect(),
                requests: Mutex::default(),
            }
        }

        /// The URLs asked for so far, in order.
        pub(crate) fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl HttpCache for FakeHttp {
        fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, anyhow::Result<Option<Bytes>>> {
            async move {
                self.requests.lock().unwrap().push(url.to_owned());
                Ok(self.files.get(url).cloned())
            }
            .boxed()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serves HTTP/1.1 on a local port, and returns its URL and the number of requests so far.
    async fn serve() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8(request).unwrap();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let count = counter.fetch_add(1, Ordering::SeqCst);
                let (status, headers, body) = match path {
                    "/found" | "/dir/found" => ("200 OK", String::new(), "hello"),
                    "/moved" => ("302 Found", "Location: /found\r\n".to_owned(), ""),
                    "/dir/moved" => (
                        "301 Moved Permanently",
                        "Location: found\r\n".to_owned(),
                        "",
                    ),
                    "/elsewhere" => (
                        "307 Temporary Redirect",
                        format!("Location: http://{address}/found\r\n"),
                        "",
                    ),
                    "/loop" => ("302 Found", "Location: /loop\r\n".to_owned(), ""),
                    "/broken" => ("500 Internal Server Error", String::new(), "oops"),
                    "/forbidden" => ("403 Forbidden", String::new(), "no"),
                    // Fails until the third request to the server.
                    "/flaky" if count < 2 => ("503 Service Unavailable", String::new(), ""),
                    "/flaky" => ("200 OK", String::new(), "recovered"),
                    _ => ("404 Not Found", String::new(), "nothing here"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        (format!("http://{address}"), requests)
    }

    fn uncached() -> Uncached {
        Uncached {
            retry_delay: Duration::from_millis(1),
            ..Uncached::new()
        }
    }

    #[tokio::test]
    async fn downloads_every_time() {
        let (server, requests) = serve().await;
        let http = uncached();
        let url = format!("{server}/found");
        for _ in 0..2 {
            assert_eq!(http.get(&url).await.unwrap().unwrap(), "hello");
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn missing_file_is_none() {
        let (server, requests) = serve().await;
        let http = uncached();
        assert_eq!(http.get(&format!("{server}/missing")).await.unwrap(), None);
        // A missing file is an answer, which isn't asked for again.
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn follows_redirects() {
        let (server, _) = serve().await;
        let http = uncached();
        for path in ["moved", "dir/moved", "elsewhere"] {
            let body = http.get(&format!("{server}/{path}")).await.unwrap();
            assert_eq!(body.unwrap(), "hello", "{path}");
        }

        let error = http.get(&format!("{server}/loop")).await.unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!("failed to download {server}/loop: too many redirects")
        );
    }

    #[tokio::test]
    async fn retries_server_errors() {
        let (server, requests) = serve().await;
        let http = uncached();
        let body = http.get(&format!("{server}/flaky")).await.unwrap();
        assert_eq!(body.unwrap(), "recovered");
        assert_eq!(requests.load(Ordering::SeqCst), 3);

        let error = http.get(&format!("{server}/broken")).await.unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!(
                "failed to download {server}/broken: the server responded with 500 Internal \
                 Server Error"
            )
        );
        assert_eq!(requests.load(Ordering::SeqCst), 3 + ATTEMPTS as usize);

        // Asking again won't change what the client may read.
        let error = http.get(&format!("{server}/forbidden")).await.unwrap_err();
        assert!(format!("{error:#}").ends_with("403 Forbidden"), "{error:#}");
        assert_eq!(requests.load(Ordering::SeqCst), 4 + ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn reports_unreachable_servers_and_bad_urls() {
        let http = uncached();
        // Nothing listens on the port of a listener that has closed.
        let address = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let url = format!("http://{address}/file");
        let error = http.get(&url).await.unwrap_err();
        assert!(
            format!("{error:#}").starts_with(&format!("failed to download {url}: ")),
            "{error:#}"
        );

        let error = http.get("not a url").await.unwrap_err();
        assert!(
            format!("{error:#}").starts_with("failed to download not a url: invalid URL"),
            "{error:#}"
        );
    }

    #[test]
    fn redirects_resolve_against_the_redirecting_url() {
        let from: Uri = "https://example.com/a/b?query".parse().unwrap();
        for (location, expected) in [
            ("https://other.example/c", "https://other.example/c"),
            ("//other.example/c", "https://other.example/c"),
            ("/c/d?e", "https://example.com/c/d?e"),
            ("c", "https://example.com/a/c"),
        ] {
            assert_eq!(redirected(&from, location).unwrap(), expected, "{location}");
        }
    }
}
