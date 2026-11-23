use tlink_plugin_sdk::host::{LOG_INFO, log};
use tlink_plugin_sdk::serde_json::{Value, json};
use tlink_plugin_sdk::{HttpRequest, HttpResponse, LoadResponse, PluginManifest, StreamSpec, TlinkPlugin, TrackData, export_plugin};

#[derive(Default)]
struct SamplePlugin {
    greeting: String,
}

impl TlinkPlugin for SamplePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            name:        "sample-plugin".into(),
            version:     "0.1.0".into(),
            description: "Example Rust WASM plugin for Tlink".into(),
            sources:     vec!["sample".into()],
            routes:      true,
        }
    }

    fn init(&mut self, config: Value) -> Result<(), String> {
        self.greeting = config
            .get("greeting")
            .and_then(Value::as_str)
            .unwrap_or("hello from wasm")
            .to_owned();

        log(LOG_INFO, &format!("initialized sample-plugin ({})", self.greeting));
        Ok(())
    }

    fn resolve(&mut self, identifier: &str) -> Result<Option<LoadResponse>, String> {
        let Some(name) = identifier.strip_prefix("sample:") else {
            return Ok(None);
        };

        let title = name.trim();

        if title.is_empty() {
            return Ok(Some(LoadResponse::Empty));
        }

        let track = TrackData {
            identifier:  title.to_owned(),
            is_seekable: true,
            author:      "Sample Plugin".into(),
            length:      120_000,
            is_stream:   false,
            title:       title.to_owned(),
            uri:         Some(format!("https://example.invalid/{title}.mp3")),
            artwork_url: None,
            isrc:        None,
            source_name: "sample".into(),
            source_data: Vec::new(),
        };

        Ok(Some(LoadResponse::Track(track)))
    }

    fn open_stream(&mut self, track: &TrackData, start_ms: u64) -> Result<StreamSpec, String> {
        let url = track.uri.clone().ok_or_else(|| "track has no uri".to_owned())?;

        Ok(StreamSpec {
            url,
            headers:      Vec::new(),
            extension:    Some("mp3".into()),
            mime:         Some("audio/mpeg".into()),
            starts_at_ms: start_ms,
        })
    }

    fn http_request(&mut self, request: HttpRequest) -> Result<HttpResponse, String> {
        if request.method == "GET" && request.path == "/ping" {
            return Ok(HttpResponse::json(
                200,
                &json!({
                    "ok": true,
                    "greeting": self.greeting,
                    "query": request.query,
                }),
            ));
        }

        Ok(HttpResponse::not_found())
    }
}

export_plugin!(SamplePlugin);
