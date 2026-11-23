use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use reqwest::Method;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tlink_audio::MediaInput;
use tlink_plugin_sdk::host::{LOG_DEBUG, LOG_ERROR, LOG_INFO, LOG_WARN};
use tlink_plugin_sdk::{
    AbiEnvelope, HostHttpRequest, HostHttpResponse, HttpRequest, HttpResponse, LoadResponse, OpenStreamInput, PluginManifest, StreamSpec, TrackData,
};
use tlink_protocol::{DecodedTrack, Exception, LoadResult, Playlist, PlaylistInfo, PluginEntry, Severity, Track, TrackInfo};
use tlink_sources::stream::{HttpRequestSpec, HttpStream};
use tlink_sources::{HttpClients, OpenedStream, SourceError, SourceManager, Sources, make_track};
use tokio::runtime::Handle;
use tracing::{debug, error, info, warn};
use wasmtime::{Caller, Engine, Instance, Linker, Memory, Module, Store, TypedFunc};

#[derive(Debug, Error)]
pub enum PluginError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wasm error: {0}")]
    Wasm(#[from] wasmtime::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("download failed: {0}")]
    Download(String),
    #[error("plugin error: {0}")]
    Plugin(String),
}

#[derive(Debug, Clone)]
pub struct PluginDownload {
    pub url:      String,
    pub filename: Option<String>,
}

struct HostState {
    plugin_name: String,
    http:        HttpClients,
    runtime:     Handle,
    last_result: Vec<u8>,
}

struct PluginRuntime {
    store:      Store<HostState>,
    memory:     Memory,
    alloc:      TypedFunc<u32, u32>,
    dealloc:    TypedFunc<(u32, u32), ()>,
    instance:   Instance,
}

impl PluginRuntime {
    fn write_guest(&mut self, bytes: &[u8]) -> Result<(u32, u32), PluginError> {
        let len = bytes.len() as u32;

        if len == 0 {
            return Ok((0, 0));
        }

        let ptr = self.alloc.call(&mut self.store, len)?;
        self.memory
            .write(&mut self.store, ptr as usize, bytes)
            .map_err(|error| PluginError::Plugin(error.to_string()))?;

        Ok((ptr, len))
    }

    fn read_packed<T: DeserializeOwned>(&mut self, packed: u64) -> Result<T, PluginError> {
        let ptr = (packed >> 32) as u32;
        let len = (packed & 0xFFFF_FFFF) as u32;

        let mut buf = vec![0u8; len as usize];

        if len > 0 {
            self.memory
                .read(&self.store, ptr as usize, &mut buf)
                .map_err(|error| PluginError::Plugin(error.to_string()))?;
            let _ = self.dealloc.call(&mut self.store, (ptr, len));
        }

        let envelope: AbiEnvelope<T> = serde_json::from_slice(&buf)?;

        match envelope {
            AbiEnvelope::Ok { value } => Ok(value),
            AbiEnvelope::Err { error } => Err(PluginError::Plugin(error)),
        }
    }

    fn call_no_arg<T: DeserializeOwned>(&mut self, name: &str) -> Result<T, PluginError> {
        let func   = self.instance.get_typed_func::<(), u64>(&mut self.store, name)?;
        let packed = func.call(&mut self.store, ())?;
        self.read_packed(packed)
    }

    fn call_bytes<T: DeserializeOwned>(&mut self, name: &str, input: &[u8]) -> Result<T, PluginError> {
        let func       = self.instance.get_typed_func::<(u32, u32), u64>(&mut self.store, name)?;
        let (ptr, len) = self.write_guest(input)?;
        let packed     = func.call(&mut self.store, (ptr, len))?;

        if ptr != 0 && len != 0 {
            let _ = self.dealloc.call(&mut self.store, (ptr, len));
        }

        self.read_packed(packed)
    }
}

pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    runtime:      Mutex<PluginRuntime>,
}

impl LoadedPlugin {
    fn resolve(&self, identifier: &str) -> Result<Option<LoadResponse>, PluginError> {
        self.runtime.lock().call_bytes("tlink_resolve", identifier.as_bytes())
    }

    fn open_stream(&self, track: &TrackData, start_ms: u64) -> Result<StreamSpec, PluginError> {
        let payload = serde_json::to_vec(&OpenStreamInput { track: track.clone(), start_ms })?;
        self.runtime.lock().call_bytes("tlink_open_stream", &payload)
    }

    fn http_request(&self, request: &HttpRequest) -> Result<HttpResponse, PluginError> {
        let payload = serde_json::to_vec(request)?;
        self.runtime.lock().call_bytes("tlink_http_request", &payload)
    }
}

pub struct PluginHost {
    engine:  Engine,
    plugins: Vec<Arc<LoadedPlugin>>,
}

impl PluginHost {
    pub fn empty() -> Result<Self, PluginError> {
        Ok(Self { engine: Engine::default(), plugins: Vec::new() })
    }

    pub async fn load_dir(
        dir: &Path,
        downloads: &[PluginDownload],
        configs: &HashMap<String, Value>,
        http: HttpClients,
        runtime: Handle,
    ) -> Result<Self, PluginError> {
        if !downloads.is_empty() {
            download_plugins(dir, downloads, &http).await?;
        }

        let mut host = Self::empty()?;

        if !dir.exists() {
            return Ok(host);
        }

        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "wasm" | "tlink"))
            })
            .collect();

        files.sort();

        for path in files {
            let bytes = std::fs::read(&path)?;
            let label = path.file_name().and_then(|name| name.to_str()).unwrap_or("plugin").to_owned();

            match host.load_bytes(&label, &bytes, configs, http.clone(), runtime.clone()) {
                Ok(plugin) => {
                    info!(
                        plugin = plugin.manifest.name,
                        version = plugin.manifest.version,
                        sources = ?plugin.manifest.sources,
                        routes = plugin.manifest.routes,
                        "loaded wasm plugin"
                    );
                }
                Err(error) => {
                    warn!(file = %path.display(), %error, "failed to load wasm plugin");
                }
            }
        }

        Ok(host)
    }

    pub fn load_bytes(
        &mut self,
        label: &str,
        bytes: &[u8],
        configs: &HashMap<String, Value>,
        http: HttpClients,
        runtime: Handle,
    ) -> Result<Arc<LoadedPlugin>, PluginError> {
        let module     = Module::new(&self.engine, bytes)?;
        let mut linker = Linker::<HostState>::new(&self.engine);
        register_host_imports(&mut linker)?;

        let state = HostState {
            plugin_name: label.to_owned(),
            http,
            runtime,
            last_result: Vec::new(),
        };

        let mut store = Store::new(&self.engine, state);
        let instance  = linker.instantiate(&mut store, &module)?;
        let memory    = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| PluginError::Plugin("missing exported linear memory".into()))?;
        let alloc     = instance.get_typed_func::<u32, u32>(&mut store, "tlink_alloc")?;
        let dealloc   = instance.get_typed_func::<(u32, u32), ()>(&mut store, "tlink_dealloc")?;

        let mut plugin_runtime = PluginRuntime { store, memory, alloc, dealloc, instance };
        let manifest: PluginManifest = plugin_runtime.call_no_arg("tlink_manifest")?;

        plugin_runtime.store.data_mut().plugin_name = manifest.name.clone();

        let config_value = configs.get(&manifest.name).cloned().unwrap_or(Value::Null);
        let config_bytes = serde_json::to_vec(&config_value)?;
        let _: ()        = plugin_runtime.call_bytes("tlink_init", &config_bytes)?;

        let loaded = Arc::new(LoadedPlugin { manifest, runtime: Mutex::new(plugin_runtime) });
        self.plugins.push(Arc::clone(&loaded));
        Ok(loaded)
    }

    pub fn entries(&self) -> Vec<PluginEntry> {
        self.plugins
            .iter()
            .map(|plugin| PluginEntry { name: plugin.manifest.name.clone(), version: plugin.manifest.version.clone() })
            .collect()
    }

    pub fn sources(&self) -> Vec<Arc<dyn SourceManager>> {
        let mut list: Vec<Arc<dyn SourceManager>> = Vec::new();

        for plugin in &self.plugins {
            for source_name in &plugin.manifest.sources {
                let leaked: &'static str = Box::leak(source_name.clone().into_boxed_str());
                list.push(Arc::new(PluginSourceManager { source_name: leaked, plugin: Arc::clone(plugin) }));
            }
        }

        list
    }

    pub async fn handle_http(&self, plugin_name: &str, request: HttpRequest) -> Option<Result<HttpResponse, PluginError>> {
        let plugin = self
            .plugins
            .iter()
            .find(|plugin| plugin.manifest.routes && plugin.manifest.name.eq_ignore_ascii_case(plugin_name))
            .cloned()?;

        let result = tokio::task::spawn_blocking(move || plugin.http_request(&request))
            .await
            .map_err(|error| PluginError::Plugin(error.to_string()))
            .and_then(|inner| inner);

        Some(result)
    }
}

async fn download_plugins(dir: &Path, downloads: &[PluginDownload], http: &HttpClients) -> Result<(), PluginError> {
    std::fs::create_dir_all(dir)?;

    for item in downloads {
        let filename = match &item.filename {
            Some(name) if !name.is_empty() => name.clone(),
            _ => item
                .url
                .rsplit('/')
                .next()
                .and_then(|segment| segment.split('?').next())
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| PluginError::Download(format!("cannot infer filename from {}", item.url)))?,
        };

        let target = dir.join(&filename);

        if target.exists() {
            continue;
        }

        info!(url = item.url, path = %target.display(), "downloading plugin");
        let response = http.default_client().get(&item.url).send().await.map_err(|error| PluginError::Download(error.to_string()))?;

        if !response.status().is_success() {
            return Err(PluginError::Download(format!("{} returned HTTP {}", item.url, response.status())));
        }

        let bytes = response.bytes().await.map_err(|error| PluginError::Download(error.to_string()))?;
        std::fs::write(&target, &bytes)?;
    }

    Ok(())
}

fn register_host_imports(linker: &mut Linker<HostState>) -> Result<(), PluginError> {
    linker.func_wrap("tlink", "host_log", |mut caller: Caller<'_, HostState>, level: u32, ptr: u32, len: u32| {
        let Some(memory) = caller.get_export("memory").and_then(|export| export.into_memory()) else {
            return;
        };

        let mut buf = vec![0u8; len as usize];

        if memory.read(&caller, ptr as usize, &mut buf).is_err() {
            return;
        }

        let message = String::from_utf8_lossy(&buf);
        let plugin  = caller.data().plugin_name.clone();

        match level {
            LOG_INFO => info!(plugin, "{message}"),
            LOG_WARN => warn!(plugin, "{message}"),
            LOG_ERROR => error!(plugin, "{message}"),
            LOG_DEBUG => debug!(plugin, "{message}"),
            _ => info!(plugin, "{message}"),
        }
    })?;

    linker.func_wrap("tlink", "host_http", |mut caller: Caller<'_, HostState>, ptr: u32, len: u32| -> u32 {
        let Some(memory) = caller.get_export("memory").and_then(|export| export.into_memory()) else {
            return store_host_result(&mut caller, AbiEnvelope::<HostHttpResponse>::Err { error: "missing memory".into() });
        };

        let mut buf = vec![0u8; len as usize];

        if let Err(error) = memory.read(&caller, ptr as usize, &mut buf) {
            return store_host_result(&mut caller, AbiEnvelope::<HostHttpResponse>::Err { error: error.to_string() });
        }

        let request: HostHttpRequest = match serde_json::from_slice(&buf) {
            Ok(request) => request,
            Err(error) => return store_host_result(&mut caller, AbiEnvelope::<HostHttpResponse>::Err { error: error.to_string() }),
        };

        let http    = caller.data().http.clone();
        let runtime = caller.data().runtime.clone();
        let result  = execute_host_http(&runtime, &http, request);

        let envelope = match result {
            Ok(response) => AbiEnvelope::Ok { value: response },
            Err(error) => AbiEnvelope::Err { error },
        };

        store_host_result(&mut caller, envelope)
    })?;

    linker.func_wrap("tlink", "host_result_copy", |mut caller: Caller<'_, HostState>, dst: u32| {
        let bytes = std::mem::take(&mut caller.data_mut().last_result);

        if bytes.is_empty() {
            return;
        }

        if let Some(memory) = caller.get_export("memory").and_then(|export| export.into_memory()) {
            let _ = memory.write(&mut caller, dst as usize, &bytes);
        }
    })?;

    Ok(())
}

fn store_host_result(caller: &mut Caller<'_, HostState>, envelope: AbiEnvelope<HostHttpResponse>) -> u32 {
    let bytes                        = serde_json::to_vec(&envelope).unwrap_or_default();
    let len                          = bytes.len() as u32;
    caller.data_mut().last_result    = bytes;
    len
}

fn execute_host_http(runtime: &Handle, http: &HttpClients, request: HostHttpRequest) -> Result<HostHttpResponse, String> {
    let method = Method::from_bytes(request.method.as_bytes()).map_err(|error| error.to_string())?;
    let mut headers = HeaderMap::new();

    for (name, value) in request.headers {
        let name  = HeaderName::from_bytes(name.as_bytes()).map_err(|error| error.to_string())?;
        let value = HeaderValue::from_str(&value).map_err(|error| error.to_string())?;
        headers.insert(name, value);
    }

    runtime.block_on(async move {
        let response = http
            .send(false, |client| {
                let mut builder = client.request(method.clone(), &request.url).headers(headers.clone());

                if !request.body.is_empty() {
                    builder = builder.body(request.body.clone());
                }

                builder.send()
            })
            .await
            .map_err(|error| error.to_string())?;

        let status           = response.status().as_u16();
        let response_headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str().to_owned(), value.to_owned())))
            .collect();
        let body             = response.bytes().await.map_err(|error| error.to_string())?.to_vec();

        Ok(HostHttpResponse { status, headers: response_headers, body })
    })
}

struct PluginSourceManager {
    source_name: &'static str,
    plugin:      Arc<LoadedPlugin>,
}

#[async_trait]
impl SourceManager for PluginSourceManager {
    fn name(&self) -> &'static str {
        self.source_name
    }

    async fn load(&self, _sources: &Sources, identifier: &str) -> Result<Option<LoadResult>, SourceError> {
        let plugin     = Arc::clone(&self.plugin);
        let identifier = identifier.to_owned();

        let response = tokio::task::spawn_blocking(move || plugin.resolve(&identifier))
            .await
            .map_err(|error| SourceError::Unavailable(error.to_string()))?
            .map_err(|error| SourceError::Unavailable(error.to_string()))?;

        Ok(response.map(convert_load_response))
    }

    async fn open(&self, sources: &Sources, track: &DecodedTrack, start_ms: u64) -> Result<OpenedStream, SourceError> {
        let plugin     = Arc::clone(&self.plugin);
        let track_data = to_track_data(track);

        let spec = tokio::task::spawn_blocking(move || plugin.open_stream(&track_data, start_ms))
            .await
            .map_err(|error| SourceError::Unavailable(error.to_string()))?
            .map_err(|error| SourceError::Unavailable(error.to_string()))?;

        let mut headers = HeaderMap::new();

        for (name, value) in spec.headers {
            if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(&value)) {
                headers.insert(name, value);
            }
        }

        let request          = HttpRequestSpec { url: spec.url, headers, range_window: None };
        let (stream, probe)  = HttpStream::open(sources.http.clone(), request, 0).await?;
        let mime             = spec.mime.or(probe.content_type);
        let input            = MediaInput { source: Box::new(stream), extension: spec.extension, mime };

        Ok(OpenedStream { input, starts_at_ms: spec.starts_at_ms })
    }
}

fn convert_track(data: TrackData) -> Track {
    let info = TrackInfo {
        identifier:  data.identifier,
        is_seekable: data.is_seekable,
        author:      data.author,
        length:      data.length,
        is_stream:   data.is_stream,
        position:    0,
        title:       data.title,
        uri:         data.uri,
        artwork_url: data.artwork_url,
        isrc:        data.isrc,
        source_name: data.source_name,
    };

    make_track(info, &data.source_data)
}

fn to_track_data(track: &DecodedTrack) -> TrackData {
    TrackData {
        identifier:  track.info.identifier.clone(),
        is_seekable: track.info.is_seekable,
        author:      track.info.author.clone(),
        length:      track.info.length,
        is_stream:   track.info.is_stream,
        title:       track.info.title.clone(),
        uri:         track.info.uri.clone(),
        artwork_url: track.info.artwork_url.clone(),
        isrc:        track.info.isrc.clone(),
        source_name: track.info.source_name.clone(),
        source_data: track.source_data.clone(),
    }
}

fn convert_load_response(response: LoadResponse) -> LoadResult {
    match response {
        LoadResponse::Empty => LoadResult::Empty(None),
        LoadResponse::Track(track) => LoadResult::Track(convert_track(track)),
        LoadResponse::Search(tracks) => LoadResult::Search(tracks.into_iter().map(convert_track).collect()),
        LoadResponse::Playlist { name, selected_track, tracks } => LoadResult::Playlist(Playlist {
            info:        PlaylistInfo { name, selected_track },
            plugin_info: serde_json::Map::new(),
            tracks:      tracks.into_iter().map(convert_track).collect(),
        }),
        LoadResponse::Error { message, severity } => {
            let severity = match severity.to_ascii_lowercase().as_str() {
                "fault" => Severity::Fault,
                "suspicious" => Severity::Suspicious,
                _ => Severity::Common,
            };

            LoadResult::Error(Exception::new(severity, message))
        }
    }
}
