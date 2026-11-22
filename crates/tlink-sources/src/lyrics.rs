use serde::Serialize;
use serde_json::{Map, Value};
use tlink_protocol::TrackInfo;

use crate::{SourceError, Sources};

#[derive(Debug, Clone, Serialize)]
pub struct LyricsLine {
    pub timestamp: u64,
    pub duration:  Option<u64>,
    pub line:      String,
    pub plugin:    Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Lyrics {
    pub source_name: String,
    pub provider:    String,
    pub text:        Option<String>,
    pub lines:       Option<Vec<LyricsLine>>,
    pub plugin:      Map<String, Value>,
}

pub async fn find(sources: &Sources, track: &TrackInfo) -> Result<Option<Lyrics>, SourceError> {
    let title    = clean_title(&track.title);
    let duration = (track.length / 1000).to_string();

    let exact = sources
        .http
        .send(false, |client| {
            client
                .get("https://lrclib.net/api/get")
                .query(&[("track_name", title.as_str()), ("artist_name", track.author.as_str()), ("duration", duration.as_str())])
                .send()
        })
        .await?;

    let record = if exact.status().is_success() {
        Some(exact.json::<Value>().await?)
    } else {
        let query   = format!("{title} {}", track.author);
        let results = sources.http.send(false, |client| client.get("https://lrclib.net/api/search").query(&[("q", query.as_str())]).send()).await?;
        let status  = results.status();

        if !status.is_success() {
            return Err(SourceError::Http { status: status.as_u16(), body: results.text().await?.chars().take(200).collect() });
        }

        results.json::<Vec<Value>>().await?.into_iter().next()
    };

    let Some(record) = record else {
        return Ok(None);
    };

    let plain  = record.get("plainLyrics").and_then(Value::as_str).map(str::to_owned);
    let synced = record.get("syncedLyrics").and_then(Value::as_str).map(parse_lrc);

    if plain.is_none() && synced.is_none() {
        return Ok(None);
    }

    Ok(Some(Lyrics { source_name: "lrclib".into(), provider: "LRCLIB".into(), text: plain, lines: synced, plugin: Map::new() }))
}

fn clean_title(title: &str) -> String {
    let mut clean = title.to_owned();

    for marker in ["(Official", "[Official", "(Lyric", "[Lyric", "(Audio", "[Audio", "(Music Video", "(4K"] {
        if let Some(index) = clean.find(marker) {
            clean.truncate(index);
        }
    }

    if let Some((artist, song)) = clean.split_once(" - ")
        && !artist.is_empty()
    {
        return song.trim().to_owned();
    }

    clean.trim().to_owned()
}

pub fn parse_lrc(raw: &str) -> Vec<LyricsLine> {
    let mut lines: Vec<LyricsLine> = raw
        .lines()
        .filter_map(|line| {
            let rest            = line.strip_prefix('[')?;
            let (stamp, text)   = rest.split_once(']')?;
            let (minutes, secs) = stamp.split_once(':')?;
            let minutes: u64    = minutes.parse().ok()?;
            let seconds: f64    = secs.parse().ok()?;
            Some(LyricsLine { timestamp: minutes * 60_000 + (seconds * 1000.0) as u64, duration: None, line: text.trim().to_owned(), plugin: Map::new() })
        })
        .collect();

    for index in 1..lines.len() {
        let next               = lines[index].timestamp;
        let previous           = &mut lines[index - 1];
        previous.duration      = Some(next.saturating_sub(previous.timestamp));
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_synced_lines_with_durations() {
        let lines = parse_lrc("[00:01.50] Hello\n[00:04.00] World\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].timestamp, 1_500);
        assert_eq!(lines[0].duration, Some(2_500));
        assert_eq!(lines[1].line, "World");
    }

    #[test]
    fn strips_video_suffixes() {
        assert_eq!(clean_title("Rick Astley - Never Gonna Give You Up (Official Video) (4K Remaster)"), "Never Gonna Give You Up");
    }
}
