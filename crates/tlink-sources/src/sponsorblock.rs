use serde::Serialize;
use serde_json::Value;

use crate::{SourceError, Sources};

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
