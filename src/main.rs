mod config;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tlink_audio::filters::FILTER_NAMES;
use tlink_audio::{EncoderSettings, ResamplingQuality};
use tlink_player::{PlayerContext, PlayerSettings, Scheduler};
use tlink_plugins::{PluginDownload, PluginHost};
use tlink_protocol::{Git, PluginEntry};
use tlink_server::{ServerConfig, TlsConfig};
use tlink_sources::sources::{
    AppleMusicSource, BandcampSource, DeezerConfig, DeezerSource, FloweryTtsConfig, FloweryTtsSource, HttpSource, JioSaavnSource, LocalSource, QobuzSource,
    SoundCloudSource, SpotifyConfig, SpotifySource, TidalSource, TwitchSource, VimeoSource, VkMusicSource, YandexMusicSource, YoutubeConfig, YoutubeSource,
    YtdlpConfig,
};
use tlink_sources::{HttpClients, HttpSettings, IpBlock, RoutePlanner, RoutePlannerConfig, Sources, Strategy};
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use config::{AppConfig, YtdlpPlugin};

impl YtdlpPlugin {
    fn enabled_config(self) -> Option<YtdlpConfig> {
        self.enabled.then_some(YtdlpConfig { path: self.path, extra_args: self.extra_args })
    }
}

fn config_path() -> PathBuf {
    let mut args = std::env::args().skip(1);

    while let Some(argument) = args.next() {
        if argument == "--config"
            && let Some(path) = args.next()
        {
            return PathBuf::from(path);
        }
    }

    match std::env::var("TLINK_CONFIG") {
        Ok(path) => PathBuf::from(path),
        Err(_) => PathBuf::from("application.yml"),
    }
}

fn init_logging(config: &AppConfig) -> Option<WorkerGuard> {
    let level  = config.logging.level.get("root").map(|level| level.to_lowercase());
    let filter = match std::env::var("RUST_LOG") {
        Ok(filter) => EnvFilter::new(filter),
        Err(_) => EnvFilter::new(format!("{},tlink=info", level.as_deref().unwrap_or("info"))),
    };

    let file_path = config.logging.file.path.as_deref().filter(|path| !path.is_empty());

    if let Some(directory) = file_path {
        let appender        = tracing_appender::rolling::daily(directory, "tlink.log");
        let (writer, guard) = tracing_appender::non_blocking(appender);

        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(writer))
            .init();

        return Some(guard);
    }

    tracing_subscriber::registry().with(filter).with(tracing_subscriber::fmt::layer()).init();
    None
}

fn route_planner(config: &AppConfig) -> Result<Option<Arc<RoutePlanner>>, String> {
    let Some(limit) = &config.lavalink.server.ratelimit else {
        return Ok(None);
    };

    if limit.ip_blocks.is_empty() {
        return Ok(None);
    }

    let blocks   = limit.ip_blocks.iter().map(|block| IpBlock::parse(block)).collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
    let excluded = limit.excluded_ips.iter().map(|ip| ip.parse().map_err(|_| format!("invalid excluded ip {ip}"))).collect::<Result<HashSet<_>, _>>()?;
    let strategy = Strategy::parse(&limit.strategy).map_err(|error| error.to_string())?;

    let planner = RoutePlanner::new(RoutePlannerConfig {
        strategy,
        blocks,
        excluded,
        search_triggers_fail: limit.search_triggers_fail,
        retry_limit:          limit.retry_limit,
    })
    .map_err(|error| error.to_string())?;

    Ok(Some(Arc::new(planner)))
}

fn proxy(config: &AppConfig) -> Option<String> {
    let http = config.lavalink.server.http_config.as_ref()?;
    let host = http.proxy_host.as_ref().filter(|host| !host.is_empty())?;
    let port = http.proxy_port.unwrap_or(3128);

    match (&http.proxy_user, &http.proxy_password) {
        (Some(user), Some(password)) if !user.is_empty() => Some(format!("http://{user}:{password}@{host}:{port}")),
        _ => Some(format!("http://{host}:{port}")),
    }
}

fn build_sources(config: &AppConfig) -> Result<(Sources, Vec<PluginEntry>), String> {
    let server   = &config.lavalink.server;
    let settings = HttpSettings {
        proxy:              proxy(config),
        connect_timeout:    Duration::from_millis(server.timeouts.connect_timeout_ms),
        read_timeout:       Duration::from_millis(server.timeouts.socket_timeout_ms),
        buffer_duration_ms: server.buffer_duration_ms,
    };

    let clients   = HttpClients::new(settings, route_planner(config)?).map_err(|error| error.to_string())?;
    let lavasrc   = config.plugins.lavasrc.as_ref();
    let providers = lavasrc.map(|lavasrc| lavasrc.providers.clone()).unwrap_or_else(config::default_providers);
    let mut list  = Sources::new(clients, providers);
    let mut plugins = Vec::new();
    let version     = env!("CARGO_PKG_VERSION").to_owned();

    let youtube_plugin = config.plugins.youtube.as_ref();
    let youtube_on     = youtube_plugin.map(|plugin| plugin.enabled).unwrap_or(server.sources.youtube);

    if youtube_on {
        let youtube = YoutubeConfig {
            clients:             youtube_plugin.map(|plugin| plugin.clients.clone()).unwrap_or_else(config::default_clients),
            search_enabled:      server.youtube_search_enabled,
            playlist_page_limit: server.youtube_playlist_load_limit,
            allow_direct_ids:    youtube_plugin.map(|plugin| plugin.allow_direct_video_ids).unwrap_or(true),
            po_token:            youtube_plugin.and_then(|plugin| plugin.po_token.clone()),
            visitor_data:        youtube_plugin.and_then(|plugin| plugin.visitor_data.clone()),
            pot_provider:        youtube_plugin.and_then(|plugin| plugin.pot_provider.clone()),
            ytdlp:               youtube_plugin.map(|plugin| plugin.ytdlp.clone()).unwrap_or_default().enabled_config(),
        };

        list.register(Arc::new(YoutubeSource::new(youtube).map_err(|error| error.to_string())?));
        plugins.push(PluginEntry { name: "youtube-plugin".into(), version: version.clone() });
    }

    if server.sources.soundcloud {
        list.register(Arc::new(SoundCloudSource::new(server.soundcloud_search_enabled, server.soundcloud_filter_out_preview_tracks)));
    }

    if server.sources.bandcamp {
        list.register(Arc::new(BandcampSource::new()));
    }

    if server.sources.twitch {
        list.register(Arc::new(TwitchSource::new()));
    }

    if server.sources.vimeo {
        list.register(Arc::new(VimeoSource::new()));
    }

    if server.sources.nico {
        warn!("niconico is not supported by tlink yet, the nico source stays disabled");
    }

    if let Some(lavasrc) = lavasrc {
        if lavasrc.sources.spotify {
            let spotify = lavasrc.spotify.as_ref().ok_or("plugins.lavasrc.sources.spotify is on but plugins.lavasrc.spotify is missing")?;

            list.register(Arc::new(SpotifySource::new(SpotifyConfig {
                client_id:      spotify.client_id.clone(),
                client_secret:  spotify.client_secret.clone(),
                country_code:   spotify.country_code.clone(),
                playlist_limit: spotify.playlist_load_limit,
                album_limit:    spotify.album_load_limit,
            })));
        }

        if lavasrc.sources.deezer {
            let deezer = lavasrc.deezer.as_ref();

            list.register(Arc::new(DeezerSource::with_config(DeezerConfig {
                master_decryption_key: deezer.and_then(|deezer| deezer.master_decryption_key.clone()),
                arl:                   deezer.and_then(|deezer| deezer.arl.clone()),
                formats:               deezer.map(|deezer| deezer.formats.clone()).unwrap_or_default(),
            })));
        }

        if lavasrc.sources.applemusic {
            let apple = lavasrc.applemusic.as_ref();
            list.register(Arc::new(AppleMusicSource::new(
                apple.map(|apple| apple.country_code.clone()).unwrap_or_else(|| "us".into()),
                apple.and_then(|apple| apple.media_api_token.clone()),
            )));
        }

        if lavasrc.sources.jiosaavn {
            list.register(Arc::new(JioSaavnSource::new()));
        }

        if lavasrc.sources.yandexmusic {
            let yandex = lavasrc.yandex_music.as_ref().ok_or("plugins.lavasrc.sources.yandexmusic is on but plugins.lavasrc.yandexMusic is missing")?;
            list.register(Arc::new(YandexMusicSource::new(yandex.access_token.clone())));
        }

        if lavasrc.sources.vkmusic {
            let vk = lavasrc.vk_music.as_ref().ok_or("plugins.lavasrc.sources.vkmusic is on but plugins.lavasrc.vkMusic is missing")?;
            list.register(Arc::new(VkMusicSource::new(vk.user_token.clone())));
        }

        if lavasrc.sources.tidal {
            let tidal = lavasrc.tidal.as_ref();
            list.register(Arc::new(TidalSource::new(
                tidal.map(|tidal| tidal.country_code.clone()).unwrap_or_else(|| "US".into()),
                tidal.map(|tidal| tidal.token.clone()).unwrap_or_else(|| "CzET4vdadNUFQ5JU".into()),
            )));
        }

        if lavasrc.sources.qobuz {
            let qobuz = lavasrc.qobuz.as_ref().ok_or("plugins.lavasrc.sources.qobuz is on but plugins.lavasrc.qobuz is missing")?;
            list.register(Arc::new(QobuzSource::new(qobuz.app_id.clone(), qobuz.user_oauth_token.clone())));
        }

        if lavasrc.sources.flowerytts {
            let tts = lavasrc.flowerytts.as_ref();
            list.register(Arc::new(FloweryTtsSource::new(match tts {
                Some(tts) => FloweryTtsConfig {
                    voice:        tts.voice.clone(),
                    translate:    tts.translate,
                    silence:      tts.silence,
                    speed:        tts.speed,
                    audio_format: tts.audio_format.clone(),
                },
                None => FloweryTtsConfig::default(),
            })));
        }

        plugins.push(PluginEntry { name: "lavasrc-plugin".into(), version: version.clone() });
    }

    if server.sources.local {
        list.register(Arc::new(LocalSource));
    }

    Ok((list, plugins))
}

fn resampling(raw: &str) -> Result<ResamplingQuality, String> {
    match raw.to_uppercase().as_str() {
        "LOW" => Ok(ResamplingQuality::Low),
        "MEDIUM" => Ok(ResamplingQuality::Medium),
        "HIGH" => Ok(ResamplingQuality::High),
        other => Err(format!("unknown resamplingQuality {other}, use LOW, MEDIUM or HIGH")),
    }
}

async fn run(config: AppConfig) -> Result<(), String> {
    let (mut sources, mut plugins) = build_sources(&config)?;
    let downloads: Vec<PluginDownload> = config
        .tlink
        .plugins
        .iter()
        .map(|entry| PluginDownload { url: entry.url.clone(), filename: entry.filename.clone() })
        .collect();

    let plugin_host = PluginHost::load_dir(
        std::path::Path::new(&config.tlink.plugins_dir),
        &downloads,
        &config.plugins.custom,
        sources.http.clone(),
        tokio::runtime::Handle::current(),
    )
    .await
    .map_err(|error| error.to_string())?;

    for source in plugin_host.sources() {
        sources.register(source);
    }

    if config.lavalink.server.sources.http {
        sources.register(Arc::new(HttpSource));
    }

    plugins.extend(plugin_host.entries());
    let plugin_host = Arc::new(plugin_host);

    let server       = &config.lavalink.server;
    let toggle                 = |entry: &Option<config::Toggle>| entry.as_ref().is_none_or(|toggle| toggle.enabled);
    let lyrics                 = toggle(&config.plugins.lavalyrics);
    let sponsorblock           = toggle(&config.plugins.sponsorblock);
    let lavasearch             = toggle(&config.plugins.lavasearch);
    let version                = env!("CARGO_PKG_VERSION").to_owned();

    for (enabled, name) in [(lyrics, "lavalyrics-plugin"), (sponsorblock, "sponsorblock-plugin"), (lavasearch, "lavasearch-plugin")] {
        if enabled {
            plugins.push(PluginEntry { name: name.into(), version: version.clone() });
        }
    }

    let enabled_filters = FILTER_NAMES
        .iter()
        .filter(|name| server.filters.get(**name).copied().unwrap_or(true))
        .map(|name| (*name).to_owned())
        .collect();

    let threads = match config.tlink.send_threads {
        Some(threads) => threads,
        None => std::thread::available_parallelism().map(|cores| cores.get().min(4)).map_err(|error| error.to_string())?,
    };

    let players = Arc::new(PlayerContext {
        sources:   Arc::new(sources),
        scheduler: Scheduler::new(threads),
        runtime:   tokio::runtime::Handle::current(),
        settings:  PlayerSettings {
            encoder: EncoderSettings {
                complexity:       server.opus_encoding_quality,
                bitrate:          config.tlink.opus_bitrate,
                packet_loss_perc: config.tlink.packet_loss_percent,
            },
            resampling:         resampling(&server.resampling_quality)?,
            frame_buffer:       (server.frame_buffer_duration_ms / 20).clamp(3, 10) as usize,
            stuck_threshold_ms: server.track_stuck_threshold_ms,
            use_seek_ghosting:  server.use_seek_ghosting,
            voice_receive:      config.tlink.voice_receive,
        },
    });

    let address: SocketAddr = format!("{}:{}", config.server.address, config.server.port)
        .parse()
        .map_err(|_| format!("invalid server address {}:{}", config.server.address, config.server.port))?;

    let metrics_path = config.metrics.prometheus.as_ref().filter(|prometheus| prometheus.enabled).map(|prometheus| prometheus.endpoint.clone());

    let tls = match config.server.ssl.as_ref().filter(|ssl| ssl.enabled) {
        Some(ssl) => {
            let cert_path = ssl.certificate.clone().filter(|path| !path.is_empty()).ok_or("server.ssl.enabled is true but server.ssl.certificate is missing")?;
            let key_path  = ssl.private_key.clone().filter(|path| !path.is_empty()).ok_or("server.ssl.enabled is true but server.ssl.privateKey is missing")?;
            Some(TlsConfig { cert_path, key_path })
        }
        None => None,
    };

    let server_config = ServerConfig {
        address,
        password:               server.password.clone(),
        player_update_interval: server.player_update_interval,
        enabled_filters,
        plugins,
        metrics_path,
        lyrics,
        sponsorblock,
        lavasearch,
        log_requests:           config.logging.request.enabled,
        tls,
        build_time:             env!("TLINK_BUILD_TIME").parse::<i64>().expect("valid build time"),
        git:                    Git {
            branch:      env!("TLINK_GIT_BRANCH").to_owned(),
            commit:      env!("TLINK_GIT_COMMIT").to_owned(),
            commit_time: env!("TLINK_GIT_TIME").parse::<i64>().expect("valid git commit time"),
        },
    };

    info!(sources = ?players.sources.names(), send_threads = threads, "starting tlink {version}");
    let state = tlink_server::build_state_with_plugins(server_config, Arc::clone(&players.sources), players, Some(plugin_host));
    tlink_server::serve(state).await.map_err(|error| error.to_string())
}

fn main() -> ExitCode {
    let path = config_path();

    let config = match config::load(&path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("failed to load config {}: {error}", path.display());
            return ExitCode::FAILURE;
        }
    };

    let _guard = init_logging(&config);

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("tlink-io").build() {
        Ok(runtime) => runtime,
        Err(error) => {
            error!(%error, "failed to start the async runtime");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            error!(%error, "tlink stopped");
            ExitCode::FAILURE
        }
    }
}
