use serde::Serialize;
use serde_json::{Value, json};

use crate::sources::youtube::{find_all, parse_duration, text};
use crate::{SourceError, Sources};

const WEB_VERSION: &str = "2.20251120.01.00";

pub const CATEGORIES: [&str; 9] = ["sponsor", "selfpromo", "interaction", "intro", "outro", "preview", "music_offtopic", "filler", "poi_highlight"];

#[derive(Debug, Clone, Serialize)]
pub struct Segment {
    pub category: String,
    pub start:    u64,
    pub end:      u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Chapter {
    pub name:     String,
    pub start:    u64,
    pub end:      u64,
    pub duration: u64,
}

pub async fn segments(sources: &Sources, video_id: &str, categories: &[String]) -> Result<Vec<Segment>, SourceError> {
    let categories = serde_json::to_string(categories)?;
    let response   = sources
        .http
        .send(false, |client| {
            client
                .get("https://sponsor.ajay.app/api/skipSegments")
                .query(&[("videoID", video_id), ("categories", categories.as_str())])
                .send()
        })
        .await?;

    if response.status().as_u16() == 404 {
        return Ok(Vec::new());
    }

    let status = response.status();
    let body   = response.text().await?;

    if !status.is_success() {
        return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(200).collect() });
    }

    let items: Vec<Value> = serde_json::from_str(&body)?;

    Ok(items
        .iter()
        .filter_map(|item| {
            let range = item.get("segment")?.as_array()?;
            Some(Segment {
                category: item.get("category")?.as_str()?.to_owned(),
                start:    (range.first()?.as_f64()? * 1000.0) as u64,
                end:      (range.get(1)?.as_f64()? * 1000.0) as u64,
            })
        })
        .collect())
}

pub async fn chapters(sources: &Sources, video_id: &str, track_length_ms: u64) -> Result<Vec<Chapter>, SourceError> {
    let body = json!({
        "context": { "client": { "clientName": "WEB", "clientVersion": WEB_VERSION, "hl": "en", "gl": "US" } },
        "videoId": video_id,
    });

    let response = sources
        .http
        .send(false, |client| client.post("https://www.youtube.com/youtubei/v1/next?prettyPrint=false").json(&body).send())
        .await?;

    let status = response.status();
    let raw    = response.text().await?;

    if !status.is_success() {
        return Err(SourceError::Http { status: status.as_u16(), body: raw.chars().take(300).collect() });
    }

    let value: Value = serde_json::from_str(&raw)?;
    Ok(parse_chapters(&value, track_length_ms))
}

fn parse_chapters(response: &Value, track_length_ms: u64) -> Vec<Chapter> {
    let mut entries: Vec<(String, u64)> = find_all(response, "chapterRenderer")
        .into_iter()
        .filter_map(|item| {
            let name  = text(item.get("title"))?;
            let start = item.get("timeRangeStartMillis")?.as_u64()?;
            Some((name, start))
        })
        .collect();

    if entries.is_empty() {
        entries = find_all(response, "macroMarkersListItemRenderer")
            .into_iter()
            .filter_map(|item| {
                let name  = text(item.get("title"))?;
                let start = text(item.get("timeDescription")).and_then(|raw| parse_duration(&raw))?;
                Some((name, start))
            })
            .collect();
    }

    let mut chapters = Vec::with_capacity(entries.len());

    for (index, (name, start)) in entries.iter().enumerate() {
        let end = entries.get(index + 1).map(|(_, next)| *next).unwrap_or_else(|| track_length_ms.max(*start));
        chapters.push(Chapter { name: name.clone(), start: *start, end, duration: end.saturating_sub(*start) });
    }

    chapters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chapter_renderers() {
        let response = json!({
            "items": [
                { "chapterRenderer": { "title": { "simpleText": "Intro" }, "timeRangeStartMillis": 0 } },
                { "chapterRenderer": { "title": { "simpleText": "Main" }, "timeRangeStartMillis": 67_000 } },
            ]
        });

        let chapters = parse_chapters(&response, 120_000);
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].name, "Intro");
        assert_eq!(chapters[0].start, 0);
        assert_eq!(chapters[0].end, 67_000);
        assert_eq!(chapters[0].duration, 67_000);
        assert_eq!(chapters[1].name, "Main");
        assert_eq!(chapters[1].start, 67_000);
        assert_eq!(chapters[1].end, 120_000);
        assert_eq!(chapters[1].duration, 53_000);
    }
}
