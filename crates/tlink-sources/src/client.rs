use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use reqwest::{Client, Proxy, Response, StatusCode};

use crate::SourceError;
use crate::routeplanner::RoutePlanner;

pub const BROWSER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const CLIENT_CACHE_LIMIT: usize = 256;

#[derive(Debug, Clone)]
pub struct HttpSettings {
    pub proxy:              Option<String>,
    pub connect_timeout:    Duration,
    pub read_timeout:       Duration,
    pub buffer_duration_ms: i64,
}

#[derive(Clone)]
pub struct HttpClients {
    settings: HttpSettings,
    default:  Client,
    planner:  Option<Arc<RoutePlanner>>,
    bound:    Arc<Mutex<HashMap<IpAddr, Client>>>,
}

impl HttpClients {
    pub fn new(settings: HttpSettings, planner: Option<Arc<RoutePlanner>>) -> Result<Self, SourceError> {
        let default = build(&settings, None)?;
        Ok(Self { settings, default, planner, bound: Arc::new(Mutex::new(HashMap::new())) })
    }

    pub fn planner(&self) -> Option<&Arc<RoutePlanner>> {
        self.planner.as_ref()
    }

    pub fn prefetch_chunks(&self) -> usize {
        crate::stream::prefetch_chunks_for(self.settings.buffer_duration_ms)
    }

    pub fn default_client(&self) -> Client {
        self.default.clone()
    }

    pub fn routed(&self) -> Result<(Client, Option<IpAddr>), SourceError> {
        let Some(planner) = &self.planner else {
            return Ok((self.default.clone(), None));
        };

        let address = planner
            .next_address()
            .ok_or_else(|| SourceError::Unavailable("route planner has no usable addresses left".into()))?;

        let mut bound = self.bound.lock();

        if let Some(client) = bound.get(&address) {
            return Ok((client.clone(), Some(address)));
        }

        if bound.len() >= CLIENT_CACHE_LIMIT {
            bound.clear();
        }

        let client = build(&self.settings, Some(address))?;
        bound.insert(address, client.clone());
        Ok((client, Some(address)))
    }

    pub fn report_rate_limited(&self, address: Option<IpAddr>) {
        if let (Some(planner), Some(address)) = (&self.planner, address) {
            planner.mark_failing(address);
        }
    }

    pub async fn send<F, Fut>(&self, is_search: bool, mut build: F) -> Result<Response, SourceError>
    where
        F: FnMut(Client) -> Fut,
        Fut: Future<Output = Result<Response, reqwest::Error>>,
    {
        let (mut client, mut address) = self.routed()?;
        let mut retries               = 0u32;

        loop {
            let response = build(client).await?;

            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(response);
            }

            let Some(planner) = &self.planner else {
                return Ok(response);
            };

            let Some(current) = address else {
                return Ok(response);
            };

            if !planner.should_retry(current, retries, is_search) {
                return Ok(response);
            }

            match self.routed() {
                Ok(next) => {
                    (client, address) = next;
                    retries += 1;
                }
                Err(_) => return Ok(response),
            }
        }
    }
}

fn build(settings: &HttpSettings, local: Option<IpAddr>) -> Result<Client, SourceError> {
    let mut builder = Client::builder()
        .user_agent(BROWSER_AGENT)
        .connect_timeout(settings.connect_timeout)
        .read_timeout(settings.read_timeout)
        .cookie_store(true)
        .pool_idle_timeout(Duration::from_secs(60));

    if let Some(proxy) = &settings.proxy {
        builder = builder.proxy(Proxy::all(proxy)?);
    }

    if let Some(local) = local {
        builder = builder.local_address(local);
    }

    Ok(builder.build()?)
}
