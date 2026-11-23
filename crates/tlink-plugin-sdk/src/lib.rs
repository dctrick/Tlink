use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use serde_json;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub name:        String,
    pub version:     String,
    pub description: String,
    #[serde(default)]
    pub sources:     Vec<String>,
    #[serde(default)]
    pub routes:      bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackData {
    pub identifier:  String,
    pub is_seekable: bool,
    pub author:      String,
    pub length:      u64,
    pub is_stream:   bool,
    pub title:       String,
    pub uri:         Option<String>,
    pub artwork_url: Option<String>,
    pub isrc:        Option<String>,
    pub source_name: String,
    #[serde(default)]
    pub source_data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "camelCase")]
pub enum LoadResponse {
    Empty,
    Track(TrackData),
    Search(Vec<TrackData>),
    Playlist {
        name:           String,
        selected_track: i32,
        tracks:         Vec<TrackData>,
    },
    Error {
        message:  String,
        severity: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenStreamInput {
    pub track:    TrackData,
    pub start_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSpec {
    pub url:          String,
    #[serde(default)]
    pub headers:      Vec<(String, String)>,
    pub extension:    Option<String>,
    pub mime:         Option<String>,
    #[serde(default)]
    pub starts_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequest {
    pub method:  String,
    pub path:    String,
    pub query:   String,
    pub headers: Vec<(String, String)>,
    pub body:    Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpResponse {
    pub status:  u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body:    Vec<u8>,
}

impl HttpResponse {
    pub fn json<T: Serialize>(status: u16, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_default();
        Self { status, headers: vec![("content-type".into(), "application/json".into())], body }
    }

    pub fn text(status: u16, text: impl Into<String>) -> Self {
        Self { status, headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())], body: text.into().into_bytes() }
    }

    pub fn not_found() -> Self {
        Self::text(404, "not found")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHttpRequest {
    pub method:  String,
    pub url:     String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body:    Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHttpResponse {
    pub status:  u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body:    Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "ok", rename_all = "camelCase")]
pub enum AbiEnvelope<T> {
    #[serde(rename = "true")]
    Ok { value: T },
    #[serde(rename = "false")]
    Err { error: String },
}

pub trait TlinkPlugin: Default {
    fn manifest(&self) -> PluginManifest;

    fn init(&mut self, _config: Value) -> Result<(), String> {
        Ok(())
    }

    fn resolve(&mut self, _identifier: &str) -> Result<Option<LoadResponse>, String> {
        Ok(None)
    }

    fn open_stream(&mut self, _track: &TrackData, _start_ms: u64) -> Result<StreamSpec, String> {
        Err("open_stream not implemented".into())
    }

    fn http_request(&mut self, _request: HttpRequest) -> Result<HttpResponse, String> {
        Ok(HttpResponse::not_found())
    }
}

pub mod host {
    #[cfg(target_arch = "wasm32")]
    use super::AbiEnvelope;
    use super::{HostHttpRequest, HostHttpResponse};

    pub const LOG_INFO: u32  = 0;
    pub const LOG_WARN: u32  = 1;
    pub const LOG_ERROR: u32 = 2;
    pub const LOG_DEBUG: u32 = 3;

    #[cfg(target_arch = "wasm32")]
    #[link(wasm_import_module = "tlink")]
    unsafe extern "C" {
        fn host_log(level: u32, ptr: u32, len: u32);
        fn host_http(ptr: u32, len: u32) -> u32;
        fn host_result_copy(dst: u32);
    }

    pub fn log(level: u32, message: &str) {
        #[cfg(target_arch = "wasm32")]
        unsafe {
            host_log(level, message.as_ptr() as u32, message.len() as u32);
        }

        #[cfg(not(target_arch = "wasm32"))]
        let _ = (level, message);
    }

    pub fn http(request: &HostHttpRequest) -> Result<HostHttpResponse, String> {
        #[cfg(target_arch = "wasm32")]
        {
            let payload = serde_json::to_vec(request).map_err(|error| error.to_string())?;
            let len     = unsafe { host_http(payload.as_ptr() as u32, payload.len() as u32) } as usize;
            let mut buf = vec![0u8; len];

            if len > 0 {
                unsafe { host_result_copy(buf.as_mut_ptr() as u32) };
            }

            let envelope: AbiEnvelope<HostHttpResponse> = serde_json::from_slice(&buf).map_err(|error| error.to_string())?;

            match envelope {
                AbiEnvelope::Ok { value } => Ok(value),
                AbiEnvelope::Err { error } => Err(error),
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = request;
            Err("host::http is only available inside a wasm plugin".into())
        }
    }
}

pub fn pack_bytes(bytes: Vec<u8>) -> u64 {
    let boxed = bytes.into_boxed_slice();
    let len   = boxed.len() as u64;
    let ptr   = Box::into_raw(boxed) as *mut u8 as u64;
    (ptr << 32) | len
}

pub fn pack_result<T: Serialize>(result: Result<T, String>) -> u64 {
    let envelope = match result {
        Ok(value) => AbiEnvelope::Ok { value },
        Err(error) => AbiEnvelope::Err { error },
    };

    let bytes = serde_json::to_vec(&envelope).unwrap_or_default();
    pack_bytes(bytes)
}

#[allow(clippy::missing_safety_doc)]
pub unsafe fn read_slice<'a>(ptr: u32, len: u32) -> &'a [u8] {
    if len == 0 {
        return &[];
    }

    unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) }
}

#[macro_export]
macro_rules! export_plugin {
    ($plugin_ty:ty) => {
        static mut __TLINK_PLUGIN: Option<$plugin_ty> = None;

        #[allow(static_mut_refs)]
        fn __tlink_instance() -> &'static mut $plugin_ty {
            unsafe { __TLINK_PLUGIN.get_or_insert_with(<$plugin_ty as Default>::default) }
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn tlink_alloc(len: u32) -> u32 {
            let mut buf = Vec::<u8>::with_capacity(len as usize);
            let ptr     = buf.as_mut_ptr();
            std::mem::forget(buf);
            ptr as u32
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn tlink_dealloc(ptr: u32, len: u32) {
            if ptr == 0 || len == 0 {
                return;
            }

            unsafe {
                let _ = Vec::from_raw_parts(ptr as *mut u8, len as usize, len as usize);
            }
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn tlink_manifest() -> u64 {
            let manifest = <$plugin_ty as $crate::TlinkPlugin>::manifest(__tlink_instance());
            $crate::pack_result(Ok::<_, String>(manifest))
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn tlink_init(ptr: u32, len: u32) -> u64 {
            let bytes  = unsafe { $crate::read_slice(ptr, len) };
            let config = if bytes.is_empty() {
                $crate::serde_json::Value::Null
            } else {
                match $crate::serde_json::from_slice(bytes) {
                    Ok(value) => value,
                    Err(error) => return $crate::pack_result::<()>(Err(error.to_string())),
                }
            };

            $crate::pack_result(<$plugin_ty as $crate::TlinkPlugin>::init(__tlink_instance(), config))
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn tlink_resolve(ptr: u32, len: u32) -> u64 {
            let bytes      = unsafe { $crate::read_slice(ptr, len) };
            let identifier = match std::str::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) => return $crate::pack_result::<Option<$crate::LoadResponse>>(Err(error.to_string())),
            };

            $crate::pack_result(<$plugin_ty as $crate::TlinkPlugin>::resolve(__tlink_instance(), identifier))
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn tlink_open_stream(ptr: u32, len: u32) -> u64 {
            let bytes = unsafe { $crate::read_slice(ptr, len) };
            let input: $crate::OpenStreamInput = match $crate::serde_json::from_slice(bytes) {
                Ok(input) => input,
                Err(error) => return $crate::pack_result::<$crate::StreamSpec>(Err(error.to_string())),
            };

            $crate::pack_result(<$plugin_ty as $crate::TlinkPlugin>::open_stream(__tlink_instance(), &input.track, input.start_ms))
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn tlink_http_request(ptr: u32, len: u32) -> u64 {
            let bytes = unsafe { $crate::read_slice(ptr, len) };
            let req: $crate::HttpRequest = match $crate::serde_json::from_slice(bytes) {
                Ok(req) => req,
                Err(error) => return $crate::pack_result::<$crate::HttpResponse>(Err(error.to_string())),
            };

            $crate::pack_result(<$plugin_ty as $crate::TlinkPlugin>::http_request(__tlink_instance(), req))
        }
    };
}
