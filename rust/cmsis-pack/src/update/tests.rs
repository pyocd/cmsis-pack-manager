//! Tests of the update logic against fake servers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Error};
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{stream, FutureExt, StreamExt};
use reqwest::Url;

use crate::update::download::{DownloadConfig, DownloadContext, Fetch, Fetched};

/// A server answering from a route table.
struct Server {
    /// Status of the answer to paths missing from `routes`.
    default_status: u16,
    routes: HashMap<String, (u16, String)>,
    hits: HashMap<String, usize>,
}

/// Servers by host name; requests to other hosts are refused.
#[derive(Clone, Default)]
struct FakeWeb(Arc<Mutex<HashMap<String, Server>>>);

fn host_and_path(url: &str) -> (String, String) {
    let url: Url = url.parse().unwrap();
    (url.host_str().unwrap().to_string(), url.path().to_string())
}

impl FakeWeb {
    /// Add a server answering `default_status` to unknown paths.
    fn server(&self, host: &str, default_status: u16) {
        let server = Server {
            default_status,
            routes: HashMap::new(),
            hits: HashMap::new(),
        };
        self.0.lock().unwrap().insert(host.to_string(), server);
    }

    fn route(&self, url: &str, status: u16, body: &str) {
        let (host, path) = host_and_path(url);
        let mut servers = self.0.lock().unwrap();
        let server = servers.get_mut(&host).unwrap();
        server.routes.insert(path, (status, body.to_string()));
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
        let reply = {
            let mut servers = self.0.lock().unwrap();
            servers.get_mut(&host).map(|server| {
                *server.hits.entry(path.clone()).or_default() += 1;
                let default = (server.default_status, String::from("error"));
                server.routes.get(&path).cloned().unwrap_or(default)
            })
        };
        async move {
            let (status, body) = reply.ok_or_else(|| anyhow!("connection refused"))?;
            Ok(Fetched {
                status,
                body: stream::once(async move { Ok(Bytes::from(body)) }).boxed(),
            })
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
