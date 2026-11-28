use std::fmt;
use std::fs::{create_dir_all, rename, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Error};
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::TryStreamExt;
use reqwest::{redirect, Url};
use reqwest::{Client, ClientBuilder};
use tokio::time::Duration;

use crate::pack_index::{PdscRef, Pidx, Vidx};
use crate::pdsc::Package;
use crate::utils::parse::FromElem;
use futures::stream::{self, FuturesUnordered};
use futures::{FutureExt, StreamExt};
use std::collections::{HashMap, HashSet, VecDeque};

const CONCURRENCY: usize = 32;
const HOST_LIMIT: usize = 6;
const MAX_RETRIES: usize = 3;
const CONNECT_TIMEOUT: u64 = 15;
const READ_TIMEOUT: u64 = 15;

/// `base` and `file` separated by exactly one `/`: index files give base URLs
/// both with and without a trailing slash.
fn join_url(base: &str, file: &str) -> String {
    if base.ends_with('/') {
        format!("{}{}", base, file)
    } else {
        format!("{}/{}", base, file)
    }
}

/// URL of the PDSC file of a pack index entry.
fn pdsc_url(pdsc: &PdscRef) -> String {
    join_url(&pdsc.url, &format!("{}.{}.pdsc", pdsc.vendor, pdsc.name))
}

/// URL of the vendor index file of a vendor index entry.
fn pidx_url(pidx: &Pidx) -> String {
    join_url(&pidx.url, &format!("{}.pidx", pidx.vendor))
}

/// Key identifying a server, for per-server connection limits: the host name,
/// plus the port when one is given explicitly.
fn server_key(url: &Url) -> Option<String> {
    url.host_str().map(|host| match url.port() {
        Some(port) => format!("{}:{}", host, port),
        None => host.to_string(),
    })
}

/// Why an index file could not be obtained.
enum IndexError {
    /// Not attempted: the URL is invalid.
    Invalid(String),
    Failed(Error),
}

impl IndexError {
    fn retryable(&self) -> bool {
        matches!(self, IndexError::Failed(_))
    }
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IndexError::Invalid(reason) => f.write_str(reason),
            IndexError::Failed(err) => err.fmt(f),
        }
    }
}

pub trait DownloadConfig {
    fn pack_store(&self) -> PathBuf;
}

#[allow(clippy::wrong_self_convention)]
pub trait IntoDownload {
    fn into_uri(&self) -> Result<Url, Error>;
    fn into_fd<D: DownloadConfig>(&self, _: &D) -> PathBuf;
}

impl IntoDownload for PdscRef {
    fn into_uri(&self) -> Result<Url, Error> {
        Ok(pdsc_url(self).parse()?)
    }

    fn into_fd<D: DownloadConfig>(&self, config: &D) -> PathBuf {
        let PdscRef {
            vendor,
            name,
            version,
            ..
        } = self;
        let mut filename = config.pack_store();
        let pdscname = format!("{}.{}.{}.pdsc", vendor, name, version);
        filename.push(pdscname);
        filename
    }
}

impl IntoDownload for &Package {
    fn into_uri(&self) -> Result<Url, Error> {
        let Package {
            name,
            vendor,
            url,
            releases,
            ..
        } = *self;
        let version: &str = releases.latest_release().version.as_ref();
        let file = format!("{}.{}.{}.pack", vendor, name, version);
        Ok(join_url(url, &file).parse()?)
    }

    fn into_fd<D: DownloadConfig>(&self, config: &D) -> PathBuf {
        let Package {
            name,
            vendor,
            releases,
            ..
        } = *self;
        let version: &str = releases.latest_release().version.as_ref();
        let mut filename = config.pack_store();
        filename.push(Path::new(vendor));
        filename.push(Path::new(name));
        filename.push(format!("{}.pack", version));
        filename
    }
}

/// The answer to a GET request.
pub(crate) struct Fetched {
    pub(crate) status: u16,
    pub(crate) body: BoxStream<'static, Result<Bytes, Error>>,
}

impl Fetched {
    async fn text(self) -> Result<String, Error> {
        let chunks: Vec<Bytes> = self.body.try_collect().await?;
        Ok(String::from_utf8_lossy(&chunks.concat()).into_owned())
    }
}

/// Sends the GET requests of downloads: over HTTP, or to a fake in tests.
pub(crate) trait Fetch: Send + Sync {
    fn get(&self, url: Url) -> BoxFuture<'static, Result<Fetched, Error>>;
}

struct Http(Client);

impl Fetch for Http {
    fn get(&self, url: Url) -> BoxFuture<'static, Result<Fetched, Error>> {
        let request = self.0.get(url).send();
        async move {
            let response = request.await?;
            Ok(Fetched {
                status: response.status().as_u16(),
                body: response.bytes_stream().map_err(Error::from).boxed(),
            })
        }
        .boxed()
    }
}

async fn save_response(response: Fetched, dest: PathBuf) -> Result<(usize, PathBuf), Error> {
    let temp = dest.with_extension("part");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temp);

    let mut file = match file {
        Err(err) => return Err(anyhow!(err.to_string())),
        Ok(f) => f,
    };

    let mut fsize: usize = 0;
    let mut stream = response.body;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                fsize += bytes.len();

                if let Err(err) = file.write_all(bytes.as_ref()) {
                    let _ = std::fs::remove_file(temp);
                    return Err(anyhow!(err.to_string()));
                }
            }
            Err(err) => {
                let _ = std::fs::remove_file(temp);
                return Err(anyhow!(err.to_string()));
            }
        }
    }
    // Files are never downloaded again once present: an empty one would stay.
    if fsize == 0 {
        let _ = std::fs::remove_file(temp);
        return Err(anyhow!("empty response"));
    }
    if let Err(err) = rename(&temp, &dest) {
        let _ = std::fs::remove_file(temp);
        return Err(anyhow!(err.to_string()));
    }
    Ok((fsize, dest))
}

async fn download_to_file(
    fetch: Arc<dyn Fetch>,
    source: Url,
    dest: PathBuf,
) -> Result<(usize, PathBuf), Error> {
    if let Some(parent) = dest.parent() {
        create_dir_all(parent)
            .map_err(|err| anyhow!("could not create {}: {}", parent.display(), err))?;
    }
    let response = fetch.get(source).await?;
    let rc = response.status;
    if rc >= 400 {
        return Err(anyhow!("Response code in invalid range: {}", rc));
    }
    save_response(response, dest).await
}

pub trait DownloadProgress: Send {
    /// Number of files to process.
    fn size(&self, files: usize);
    /// A download has finished: its size in bytes, or 0 if it failed.
    fn progress(&self, bytes: usize);
    /// A file has been processed: downloaded, failed, or already present.
    fn complete(&self);
    fn for_file(&self, file: &str) -> Self;
}

impl DownloadProgress for () {
    fn size(&self, _: usize) {}
    fn progress(&self, _: usize) {}
    fn complete(&self) {}
    fn for_file(&self, _: &str) -> Self {}
}

pub struct DownloadContext<'a, Conf, Prog>
where
    Conf: DownloadConfig,
    Prog: DownloadProgress + 'a,
{
    config: &'a Conf,
    prog: Prog,
    fetch: Arc<dyn Fetch>,
}

impl<'a, Conf, Prog> DownloadContext<'a, Conf, Prog>
where
    Conf: DownloadConfig,
    Prog: DownloadProgress + 'a,
{
    pub fn new(config: &'a Conf, prog: Prog) -> Result<Self, Error> {
        let client = ClientBuilder::new()
            .redirect(redirect::Policy::limited(5))
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT))
            .read_timeout(Duration::from_secs(READ_TIMEOUT))
            .build()?;
        Ok(Self::with_fetch(config, prog, Arc::new(Http(client))))
    }

    pub(crate) fn with_fetch(config: &'a Conf, prog: Prog, fetch: Arc<dyn Fetch>) -> Self {
        DownloadContext {
            config,
            prog,
            fetch,
        }
    }

    pub async fn download_iterator<I>(&'a self, iter: I) -> Vec<PathBuf>
    where
        I: IntoIterator + 'a,
        <I as IntoIterator>::Item: IntoDownload,
    {
        let to_dl: Vec<(Url, String, PathBuf)> = iter
            .into_iter()
            .filter_map(|i| {
                if let Ok(uri) = i.into_uri() {
                    server_key(&uri).map(|host| (uri, host, i.into_fd(self.config)))
                } else {
                    None
                }
            })
            .collect();
        self.prog.size(to_dl.len());

        let mut results: Vec<PathBuf> = vec![];
        // Files are never downloaded again once present.
        let mut pending: VecDeque<(Url, String, PathBuf)> = VecDeque::new();
        for (source, host, dest) in to_dl {
            if dest.exists() {
                self.prog.complete();
                results.push(dest);
            } else {
                pending.push_back((source, host, dest));
            }
        }

        // Downloads in progress, per host and in total.
        let mut active: HashMap<String, usize> = HashMap::new();
        let mut running = FuturesUnordered::new();
        loop {
            // Start downloads up to the limits; those to a host at its limit
            // wait for one of its downloads to finish.
            let mut waiting = VecDeque::new();
            while running.len() < CONCURRENCY {
                let (source, host, dest) = match pending.pop_front() {
                    Some(item) => item,
                    None => break,
                };
                let count = active.entry(host.clone()).or_insert(0);
                if *count >= HOST_LIMIT {
                    waiting.push_back((source, host, dest));
                    continue;
                }
                *count += 1;
                let task = tokio::spawn(download_to_file(self.fetch.clone(), source.clone(), dest));
                running.push(task.map(move |joined| (host, source, joined)));
            }
            waiting.append(&mut pending);
            pending = waiting;

            // Nothing running means nothing waits for a host either.
            let (host, url, joined) = match running.next().await {
                Some(done) => done,
                None => break,
            };
            if let Some(count) = active.get_mut(&host) {
                *count -= 1;
            }
            match joined {
                Ok(Ok((size, path))) => {
                    self.prog.progress(size);
                    results.push(path);
                }
                Ok(Err(err)) => {
                    log::warn!("Download of {} failed: {}", url, err);
                    self.prog.progress(0);
                }
                // The task panicked: report it like a failed download.
                Err(err) => {
                    log::error!("Download of {} failed: {}", url, err);
                    self.prog.progress(0);
                }
            }
            self.prog.complete();
        }

        results
    }

    pub(crate) async fn update_vidx<I>(&'a self, list: I) -> Result<Vec<PathBuf>, Error>
    where
        I: IntoIterator + 'a,
        <I as IntoIterator>::Item: Into<String>,
    {
        let mut downloaded: HashMap<String, bool> = HashMap::new();
        let mut failures: HashMap<String, usize> = HashMap::new();
        let mut urls: Vec<String> = list.into_iter().map(|x| x.into()).collect();
        let mut vidxs: Vec<Vidx> = Vec::new();
        loop {
            // Remove from list all duplicate URLs and those already downloaded
            let mut seen = HashSet::new();
            urls.retain(|u| seen.insert(u.clone()) && !*downloaded.get(u).unwrap_or(&false));

            // Fetch concurrently; `buffered` keeps the results in list order,
            // which decides the entry kept for a pack listed several times.
            let fetched: Vec<(String, Result<Vidx, IndexError>)> = stream::iter(urls)
                .map(|url| async move {
                    let result = self.fetch_index(&url).await;
                    (url, result)
                })
                .buffered(CONCURRENCY)
                .collect()
                .await;
            let mut next: Vec<String> = Vec::new();
            for (url, result) in fetched {
                match result {
                    Ok(t) => {
                        log::info!("Downloaded {}", url);
                        downloaded.insert(url, true);
                        for v in &t.vendor_index {
                            let u = pidx_url(v);
                            if !downloaded.contains_key(&u) {
                                downloaded.insert(u.clone(), false);
                                next.push(u);
                            }
                        }
                        vidxs.push(t);
                    }
                    Err(err) => {
                        let tries = failures.entry(url.clone()).or_insert(0);
                        *tries += 1;
                        if err.retryable() && *tries < MAX_RETRIES {
                            next.push(url);
                        } else {
                            log::warn!("Could not download {}: {}", url, err);
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            urls = next;
        }

        // A pack may be listed by several indexes: keep its first entry.
        let mut seen = HashSet::new();
        let pdscs: Vec<PdscRef> = vidxs
            .into_iter()
            .flat_map(|v| v.pdsc_index)
            .filter(|p| seen.insert(pdsc_url(p)))
            .collect();
        log::info!("Found {} Pdsc entries", pdscs.len());

        Ok(self.download_iterator(pdscs.into_iter()).await)
    }

    async fn fetch_text(&self, uri: Url) -> Result<String, Error> {
        let response = self.fetch.get(uri).await?;
        if response.status >= 400 {
            return Err(anyhow!(
                "Response code in invalid range: {}",
                response.status
            ));
        }
        response.text().await
    }

    /// Download and parse an index file.
    async fn fetch_index(&self, url: &str) -> Result<Vidx, IndexError> {
        let uri = url
            .parse::<Url>()
            .map_err(|err| IndexError::Invalid(format!("invalid URL: {}", err)))?;
        let text = self.fetch_text(uri).await.map_err(IndexError::Failed)?;
        Vidx::from_string(&text)
            .map_err(|err| IndexError::Failed(anyhow!("invalid index: {}", err)))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn urls_with_and_without_trailing_slash() {
        let pidx = |url: &str| Pidx {
            url: url.to_string(),
            vendor: "Acme".to_string(),
            date: None,
        };
        assert_eq!(pidx_url(&pidx("http://h/p/")), "http://h/p/Acme.pidx");
        assert_eq!(pidx_url(&pidx("http://h/p")), "http://h/p/Acme.pidx");

        let pdsc = |url: &str| PdscRef {
            url: url.to_string(),
            vendor: "Acme".to_string(),
            name: "DFP".to_string(),
            version: "1.0.0".to_string(),
            date: None,
            deprecated: None,
            replacement: None,
            size: None,
        };
        for base in ["http://h/p/", "http://h/p"] {
            assert_eq!(pdsc_url(&pdsc(base)), "http://h/p/Acme.DFP.pdsc");
            assert_eq!(
                pdsc(base).into_uri().unwrap().as_str(),
                "http://h/p/Acme.DFP.pdsc"
            );
        }
    }
}
