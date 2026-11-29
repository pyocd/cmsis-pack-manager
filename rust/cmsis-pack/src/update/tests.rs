//! Tests of the update logic against fake servers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Error};
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{stream, FutureExt, StreamExt};
use reqwest::Url;
use tokio::time::{sleep, Duration};

use crate::update::download::{DownloadConfig, DownloadContext, Fetch, Fetched};

#[derive(Clone)]
enum Reply {
    Body(u16, String),
    /// The request panics.
    Panic,
}

/// A server answering from a route table.
struct Server {
    /// Status of the answer to paths missing from `routes`.
    default_status: u16,
    routes: HashMap<String, Reply>,
    hits: HashMap<String, usize>,
    /// Time taken to answer each request.
    delay: Duration,
    /// Requests being answered, and the most at any time.
    in_flight: usize,
    max_in_flight: usize,
}

/// Servers by host name; requests to other hosts are refused.
#[derive(Clone, Default)]
struct FakeWeb(Arc<Mutex<HashMap<String, Server>>>);

/// The server of `url`, with its port when explicit, and its path.
fn host_and_path(url: &str) -> (String, String) {
    let url: Url = url.parse().unwrap();
    let host = url.host_str().unwrap();
    let host = match url.port() {
        Some(port) => format!("{}:{}", host, port),
        None => host.to_string(),
    };
    (host, url.path().to_string())
}

impl FakeWeb {
    /// Add a server answering `default_status` to unknown paths.
    fn server(&self, host: &str, default_status: u16) {
        let server = Server {
            default_status,
            routes: HashMap::new(),
            hits: HashMap::new(),
            delay: Duration::ZERO,
            in_flight: 0,
            max_in_flight: 0,
        };
        self.0.lock().unwrap().insert(host.to_string(), server);
    }

    fn route(&self, url: &str, status: u16, body: &str) {
        self.reply(url, Reply::Body(status, body.to_string()));
    }

    fn reply(&self, url: &str, reply: Reply) {
        let (host, path) = host_and_path(url);
        let mut servers = self.0.lock().unwrap();
        servers.get_mut(&host).unwrap().routes.insert(path, reply);
    }

    fn set_delay(&self, host: &str, delay: Duration) {
        self.0.lock().unwrap().get_mut(host).unwrap().delay = delay;
    }

    fn max_in_flight(&self, host: &str) -> usize {
        self.0.lock().unwrap()[host].max_in_flight
    }

    fn hits(&self, url: &str) -> usize {
        let (host, path) = host_and_path(url);
        let servers = self.0.lock().unwrap();
        *servers[&host].hits.get(&path).unwrap_or(&0)
    }

    fn total_hits(&self, host: &str) -> usize {
        self.0.lock().unwrap()[host].hits.values().sum()
    }
}

impl Fetch for FakeWeb {
    fn get(&self, url: Url) -> BoxFuture<'static, Result<Fetched, Error>> {
        let (host, path) = host_and_path(url.as_str());
        let web = self.clone();
        async move {
            let delay = {
                let mut servers = web.0.lock().unwrap();
                let server = servers
                    .get_mut(&host)
                    .ok_or_else(|| anyhow!("connection refused"))?;
                *server.hits.entry(path.clone()).or_default() += 1;
                server.in_flight += 1;
                server.max_in_flight = server.max_in_flight.max(server.in_flight);
                server.delay
            };
            sleep(delay).await;
            let reply = {
                let mut servers = web.0.lock().unwrap();
                let server = servers.get_mut(&host).unwrap();
                server.in_flight -= 1;
                let default = Reply::Body(server.default_status, String::from("error"));
                server.routes.get(&path).cloned().unwrap_or(default)
            };
            match reply {
                Reply::Body(status, body) => Ok(Fetched {
                    status,
                    body: stream::once(async move { Ok(Bytes::from(body)) }).boxed(),
                }),
                Reply::Panic => panic!("request to {} panicked", url),
            }
        }
        .boxed()
    }
}

/// A pack store in a new temporary directory, removed on drop.
struct Store(PathBuf);

impl Store {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "cmsis-pack-update-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store(dir)
    }

    fn pdsc(&self, vendor: &str) -> PathBuf {
        self.0.join(format!("{}.Pack.1.0.0.pdsc", vendor))
    }
}

impl DownloadConfig for Store {
    fn pack_store(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn update(web: &FakeWeb, store: &Store, index_urls: &[&str]) -> Vec<PathBuf> {
    let urls: Vec<String> = index_urls.iter().map(|u| u.to_string()).collect();
    DownloadContext::with_fetch(store, (), Arc::new(web.clone()))
        .update_vidx(urls)
        .await
        .unwrap()
}

const PDSC: &str = r#"<package schemaVersion="1.4">
  <vendor>Good</vendor>
  <name>Pack</name>
  <description>Good pack</description>
  <url>http://example.com/</url>
  <releases><release version="1.0.0"/></releases>
  <devices>
    <family Dfamily="Fam" Dvendor="Good:1">
      <processor Dcore="Cortex-M0+"/>
      <device Dname="GOOD1"/>
    </family>
  </devices>
</package>"#;

/// An index of `<pdsc>` entries, and of `<pidx>` vendor indexes.
fn index(pdscs: &[(&str, &str)], pidxs: &[(&str, &str)]) -> String {
    let pdscs: String = pdscs
        .iter()
        .map(|(url, vendor)| {
            format!(
                r#"<pdsc url="{}" vendor="{}" name="Pack" version="1.0.0"/>"#,
                url, vendor
            )
        })
        .collect();
    let pidxs: String = pidxs
        .iter()
        .map(|(url, vendor)| format!(r#"<pidx url="{}" vendor="{}"/>"#, url, vendor))
        .collect();
    format!(
        r#"<index schemaVersion="1.0.0">
  <vendor>Test</vendor>
  <url>http://good.test/</url>
  <vindex>{}</vindex>
  <pindex>{}</pindex>
</index>"#,
        pidxs, pdscs
    )
}

const INDEX: &str = "http://good.test/index.pidx";

/// A healthy server `good.test` with one good PDSC and one missing, a server
/// `down.test` answering 503 to everything (its vendor index and 4 PDSCs),
/// and `refused.test` refusing connections (one PDSC).
fn servers() -> FakeWeb {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    web.server("down.test", 503);
    let mut pdscs = vec![
        ("http://good.test/packs/", "Good"),
        ("http://good.test/packs/", "Gone"),
        ("http://refused.test/packs/", "Refused"),
    ];
    let down = ["Down0", "Down1", "Down2", "Down3"];
    pdscs.extend(
        down.iter()
            .map(|vendor| ("http://down.test/packs/", *vendor)),
    );
    let pidxs = [("http://down.test/", "Down")];
    web.route(INDEX, 200, &index(&pdscs, &pidxs));
    web.route("http://good.test/packs/Good.Pack.pdsc", 200, PDSC);
    web
}

#[tokio::test(start_paused = true)]
async fn failed_downloads_are_tried_again_next_run() {
    let web = servers();
    let store = Store::new("retries");
    assert_eq!(update(&web, &store, &[INDEX]).await, [store.pdsc("Good")]);
    assert_eq!(std::fs::read_to_string(store.pdsc("Good")).unwrap(), PDSC);
    // Vendor index tried 3 times, then each of the 4 PDSCs once.
    assert_eq!(web.hits("http://down.test/Down.pidx"), 3);
    assert_eq!(web.total_hits("down.test"), 7);

    assert_eq!(update(&web, &store, &[INDEX]).await, [store.pdsc("Good")]);
    assert_eq!(web.total_hits("down.test"), 14);
    assert_eq!(web.hits("http://good.test/packs/Gone.Pack.pdsc"), 2);
    // Downloaded files are not downloaded again.
    assert_eq!(web.hits("http://good.test/packs/Good.Pack.pdsc"), 1);
}

#[tokio::test(start_paused = true)]
async fn duplicates_are_downloaded_once() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    // The same pack listed twice, not next to each other.
    let packs = "http://good.test/packs/";
    let pdscs = [(packs, "Good"), (packs, "Gone"), (packs, "Good")];
    web.route(INDEX, 200, &index(&pdscs, &[]));
    web.route("http://good.test/packs/Good.Pack.pdsc", 200, PDSC);
    let store = Store::new("duplicates");
    // The same index listed twice, not next to each other.
    let indexes = [INDEX, "http://good.test/other.pidx", INDEX];
    assert_eq!(update(&web, &store, &indexes).await, [store.pdsc("Good")]);
    assert_eq!(web.hits(INDEX), 1);
    assert_eq!(web.hits("http://good.test/packs/Good.Pack.pdsc"), 1);
}

/// An index of `count` packs of vendors `V0`, `V1`, ... on `good.test`.
fn many_packs(web: &FakeWeb, count: usize) {
    let vendors: Vec<String> = (0..count).map(|i| format!("V{}", i)).collect();
    let pdscs: Vec<(&str, &str)> = vendors
        .iter()
        .map(|vendor| ("http://good.test/packs/", vendor.as_str()))
        .collect();
    web.route(INDEX, 200, &index(&pdscs, &[]));
    for vendor in &vendors {
        let url = format!("http://good.test/packs/{}.Pack.pdsc", vendor);
        web.route(&url, 200, PDSC);
    }
}

#[tokio::test(start_paused = true)]
async fn downloads_per_host_are_limited() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    web.set_delay("good.test", Duration::from_millis(100));
    many_packs(&web, 20);
    let store = Store::new("host-limit");
    assert_eq!(update(&web, &store, &[INDEX]).await.len(), 20);
    // Downloads run concurrently, at most 6 per host.
    assert_eq!(web.max_in_flight("good.test"), 6);
}

#[tokio::test(start_paused = true)]
async fn a_panicking_download_does_not_stop_the_others() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    many_packs(&web, 5);
    web.reply("http://good.test/packs/V2.Pack.pdsc", Reply::Panic);
    let store = Store::new("panic");
    let mut results = update(&web, &store, &[INDEX]).await;
    results.sort();
    let expected: Vec<PathBuf> = ["V0", "V1", "V3", "V4"]
        .iter()
        .map(|vendor| store.pdsc(vendor))
        .collect();
    assert_eq!(results, expected);
}

#[tokio::test(start_paused = true)]
async fn vendor_indexes_are_fetched_concurrently() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    web.server("slow.test", 404);
    web.set_delay("slow.test", Duration::from_millis(200));
    let vendors = ["V0", "V1", "V2", "V3"];
    let pidxs: Vec<(&str, &str)> = vendors.iter().map(|v| ("http://slow.test/", *v)).collect();
    web.route(INDEX, 200, &index(&[], &pidxs));
    for vendor in vendors {
        // The PDSC files are not on the slow server.
        let pdscs = [("http://good.test/packs/", vendor)];
        let pidx = format!("http://slow.test/{}.pidx", vendor);
        web.route(&pidx, 200, &index(&pdscs, &[]));
        let pdsc = format!("http://good.test/packs/{}.Pack.pdsc", vendor);
        web.route(&pdsc, 200, PDSC);
    }
    let store = Store::new("concurrent-indexes");
    assert_eq!(update(&web, &store, &[INDEX]).await.len(), 4);
    for vendor in vendors {
        assert_eq!(web.hits(&format!("http://slow.test/{}.pidx", vendor)), 1);
    }
    // The 4 vendor indexes were requested at the same time.
    assert_eq!(web.max_in_flight("slow.test"), 4);
}

#[tokio::test(start_paused = true)]
async fn the_first_listed_index_wins() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    web.server("slow.test", 404);
    web.set_delay("slow.test", Duration::from_millis(200));
    let pidxs = [("http://slow.test/", "Slow"), ("http://good.test/", "Fast")];
    web.route(INDEX, 200, &index(&[], &pidxs));
    // Both vendor indexes list the pack, in different versions.
    let pdsc = index(&[("http://good.test/packs/", "Good")], &[]);
    web.route("http://slow.test/Slow.pidx", 200, &pdsc);
    let newer = pdsc.replace(r#"version="1.0.0""#, r#"version="2.0.0""#);
    web.route("http://good.test/Fast.pidx", 200, &newer);
    web.route("http://good.test/packs/Good.Pack.pdsc", 200, PDSC);
    let store = Store::new("first-index");
    // The slow index answers last, but is listed first.
    assert_eq!(update(&web, &store, &[INDEX]).await, [store.pdsc("Good")]);
}

#[tokio::test(start_paused = true)]
async fn empty_responses_are_not_saved() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    web.route(
        INDEX,
        200,
        &index(&[("http://good.test/packs/", "Good")], &[]),
    );
    let pdsc = "http://good.test/packs/Good.Pack.pdsc";
    web.route(pdsc, 200, "");
    let store = Store::new("empty");
    assert!(update(&web, &store, &[INDEX]).await.is_empty());
    assert!(!store.pdsc("Good").exists());
    // Not present, so tried again.
    assert!(update(&web, &store, &[INDEX]).await.is_empty());
    assert_eq!(web.hits(pdsc), 2);
}

#[tokio::test(start_paused = true)]
async fn invalid_index_urls_are_skipped() {
    let web = servers();
    let store = Store::new("invalid-url");
    let results = update(&web, &store, &["not a URL", INDEX]).await;
    assert_eq!(results, [store.pdsc("Good")]);
}

#[tokio::test(start_paused = true)]
async fn index_error_statuses_are_failures() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    // An error page that happens to parse as an index.
    web.route(
        INDEX,
        404,
        &index(&[("http://good.test/packs/", "Good")], &[]),
    );
    web.route("http://good.test/packs/Good.Pack.pdsc", 200, PDSC);
    let store = Store::new("index-status");
    assert!(update(&web, &store, &[INDEX]).await.is_empty());
    // Tried again, like any other failure.
    assert_eq!(web.hits(INDEX), 3);
}

#[tokio::test(start_paused = true)]
async fn downloads_are_limited_per_host_and_port() {
    let web = FakeWeb::default();
    web.server("good.test", 404);
    let servers = ["good.test:8001", "good.test:8002"];
    for server in servers {
        web.server(server, 404);
        web.set_delay(server, Duration::from_millis(100));
    }
    // Packs on the two servers, alternately.
    let packs: Vec<(String, String)> = (0..12)
        .map(|i| {
            (
                format!("http://{}/packs/", servers[i % 2]),
                format!("V{}", i),
            )
        })
        .collect();
    let pdscs: Vec<(&str, &str)> = packs
        .iter()
        .map(|(u, v)| (u.as_str(), v.as_str()))
        .collect();
    web.route(INDEX, 200, &index(&pdscs, &[]));
    for (url, vendor) in &packs {
        web.route(&format!("{}{}.Pack.pdsc", url, vendor), 200, PDSC);
    }
    let store = Store::new("host-port");
    assert_eq!(update(&web, &store, &[INDEX]).await.len(), 12);
    // Each server gets its own limit of 6.
    for server in servers {
        assert_eq!(web.max_in_flight(server), 6);
    }
}
