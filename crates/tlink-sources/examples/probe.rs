use std::sync::Arc;
use std::time::Duration;

use tlink_audio::{DecodedChunk, Decoder};
use tlink_protocol::{LoadResult, decode_track};
use tlink_sources::sources::{BandcampSource, DeezerSource, HttpSource, SoundCloudSource, TwitchSource, VimeoSource, YoutubeConfig, YoutubeSource};
use tlink_sources::{HttpClients, HttpSettings, Sources};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_env_filter("warn").init();
    let settings = HttpSettings { proxy: None, connect_timeout: Duration::from_secs(5), read_timeout: Duration::from_secs(15), buffer_duration_ms: 400 };
    let mut sources = Sources::new(HttpClients::new(settings, None).unwrap(), vec!["ytsearch:\"%ISRC%\"".into(), "ytsearch:%QUERY%".into()]);
    let youtube = YoutubeConfig { clients: vec!["IOS".into(), "ANDROID".into(), "ANDROID_VR".into()], search_enabled: true, playlist_page_limit: 2, allow_direct_ids: true, po_token: None, visitor_data: None, pot_provider: None, ytdlp: Some(tlink_sources::sources::YtdlpConfig { path: "yt-dlp".into(), extra_args: Vec::new() }) };
    sources.register(Arc::new(YoutubeSource::new(youtube).unwrap()));
    sources.register(Arc::new(SoundCloudSource::new(true, false)));
    sources.register(Arc::new(BandcampSource::new()));
    sources.register(Arc::new(TwitchSource::new()));
    sources.register(Arc::new(VimeoSource::new()));
    sources.register(Arc::new(DeezerSource::new()));
    sources.register(Arc::new(HttpSource));
    let sources = Arc::new(sources);

    for identifier in std::env::args().skip(1) {
        let result = sources.load(&identifier).await;
        let first = match &result {
            LoadResult::Track(track) => Some(track.clone()),
            LoadResult::Search(tracks) => tracks.first().cloned(),
            LoadResult::Playlist(playlist) => playlist.tracks.first().cloned(),
            other => {
                println!("{identifier}: {}", serde_json::to_string(other).unwrap());
                None
            }
        };

        let count = match &result {
            LoadResult::Search(tracks) => tracks.len(),
            LoadResult::Playlist(playlist) => playlist.tracks.len(),
            _ => 1,
        };

        let Some(track) = first else { continue };
        println!("{identifier}: {} items, first = {} / {} / {}ms / {}", count, track.info.title, track.info.author, track.info.length, track.info.source_name);

        let decoded = decode_track(&track.encoded).unwrap();
        let opened = match sources.open(&decoded, 0).await {
            Ok(opened) => opened,
            Err(error) => {
                println!("  open failed: {error}");
                continue;
            }
        };

        let report = tokio::task::spawn_blocking(move || {
            let mut decoder = Decoder::open(opened.input).map_err(|error| error.to_string())?;
            let passthrough = decoder.supports_passthrough();
            decoder.set_passthrough(passthrough);
            let mut pcm = 0usize;
            let mut opus = 0usize;
            let rate = decoder.sample_rate();

            let seeked = decoder.seek(150_000).map_err(|error| error.to_string())?;

            loop {
                match decoder.next_chunk().map_err(|error| error.to_string())? {
                    Some(DecodedChunk::Pcm { samples, .. }) => pcm += samples.len(),
                    Some(DecodedChunk::Opus { .. }) => opus += 1,
                    None => break,
                }
            }

            Ok::<_, String>(format!("rate={rate} passthrough={passthrough} seeked_to={seeked}ms decoded_after_seek={}s", pcm / (rate as usize * 2) + opus / 50))
        })
        .await
        .unwrap();

        println!("  decode: {report:?}");
    }
}
