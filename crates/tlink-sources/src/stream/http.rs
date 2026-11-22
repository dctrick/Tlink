use std::io::{self, Read, Seek, SeekFrom};

use bytes::Bytes;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, HeaderMap, RANGE};
use symphonia::core::io::MediaSource;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{HttpClients, SourceError};

const MAX_RETRIES: u32 = 3;

pub fn prefetch_chunks_for(buffer_duration_ms: i64) -> usize {
    if buffer_duration_ms <= 0 {
        return 1;
    }

    let clamped = buffer_duration_ms.max(40) as usize;
    ((clamped * 64) / 400).clamp(1, 1024)
}

#[derive(Clone)]
pub struct HttpRequestSpec {
    pub url:          String,
    pub headers:      HeaderMap,
    pub range_window: Option<u64>,
}

impl HttpRequestSpec {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), headers: HeaderMap::new(), range_window: None }
    }
}

pub struct HttpProbe {
    pub length:          Option<u64>,
    pub seekable:        bool,
    pub content_type:    Option<String>,
    pub icy_name:        Option<String>,
    pub icy_description: Option<String>,
}

struct ChunkReader {
    receiver: mpsc::Receiver<Result<Bytes, SourceError>>,
    current:  Bytes,
    task:     JoinHandle<()>,
}

impl Drop for ChunkReader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct HttpStream {
    runtime:  Handle,
    http:     HttpClients,
    spec:     HttpRequestSpec,
    length:   Option<u64>,
    seekable: bool,
    position: u64,
    reader:   Option<ChunkReader>,
    retries:  u32,
}

impl HttpStream {
    pub async fn open(http: HttpClients, spec: HttpRequestSpec, start: u64) -> Result<(Self, HttpProbe), SourceError> {
        let (reader, probe) = start_reader(http.clone(), spec.clone(), start, None).await?;

        let stream = Self {
            runtime:  Handle::current(),
            http,
            spec,
            length:   probe.length,
            seekable: probe.seekable,
            position: start,
            reader:   Some(reader),
            retries:  0,
        };

        Ok((stream, probe))
    }

    fn reconnect(&mut self) -> io::Result<()> {
        let future      = start_reader(self.http.clone(), self.spec.clone(), self.position, self.length);
        let (reader, _) = self.runtime.block_on(future).map_err(io::Error::other)?;
        self.reader     = Some(reader);
        Ok(())
    }
}

async fn start_reader(http: HttpClients, spec: HttpRequestSpec, start: u64, known_length: Option<u64>) -> Result<(ChunkReader, HttpProbe), SourceError> {
    let first_end = spec.range_window.map(|window| start + window - 1);
    let response  = request(&http, &spec, start, first_end).await?;
    let status    = response.status();

    if !(status.is_success()) {
        let body = response.text().await.unwrap_or_default();
        return Err(SourceError::Http { status: status.as_u16(), body: body.chars().take(300).collect() });
    }

    let headers         = response.headers();
    let total           = total_length(headers, status, start).or(known_length);
    let seekable        = status == StatusCode::PARTIAL_CONTENT || headers.get("accept-ranges").is_some_and(|value| value == "bytes");
    let content_type    = headers.get("content-type").and_then(|value| value.to_str().ok()).map(str::to_owned);
    let icy_name        = headers.get("icy-name").and_then(|value| value.to_str().ok()).map(str::to_owned);
    let icy_description = headers.get("icy-description").and_then(|value| value.to_str().ok()).map(str::to_owned);
    let probe           = HttpProbe { length: total, seekable, content_type, icy_name, icy_description };

    let (sender, receiver) = mpsc::channel(http.prefetch_chunks());

    let task = tokio::spawn(async move {
        let mut response = response;
        let mut offset   = start;

        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    offset += chunk.len() as u64;

                    if sender.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                }
                Ok(None) => {
                    let Some(window) = spec.range_window else {
                        return;
                    };

                    if total.is_some_and(|total| offset >= total) {
                        return;
                    }

                    let end  = total.map(|total| (offset + window).min(total) - 1).unwrap_or(offset + window - 1);
                    response = match request(&http, &spec, offset, Some(end)).await {
                        Ok(next) if next.status().is_success() => next,
                        Ok(next) => {
                            let _ = sender.send(Err(SourceError::Http { status: next.status().as_u16(), body: String::new() })).await;
                            return;
                        }
                        Err(error) => {
                            let _ = sender.send(Err(error)).await;
                            return;
                        }
                    };
                }
                Err(error) => {
                    let _ = sender.send(Err(SourceError::Request(error))).await;
                    return;
                }
            }
        }
    });

    Ok((ChunkReader { receiver, current: Bytes::new(), task }, probe))
}

async fn request(http: &HttpClients, spec: &HttpRequestSpec, start: u64, end: Option<u64>) -> Result<reqwest::Response, SourceError> {
    let range = match end {
        Some(end) => format!("bytes={start}-{end}"),
        None => format!("bytes={start}-"),
    };

    http.send(false, |client| client.get(&spec.url).headers(spec.headers.clone()).header(RANGE, &range).send()).await
}

fn total_length(headers: &HeaderMap, status: StatusCode, start: u64) -> Option<u64> {
    if status == StatusCode::PARTIAL_CONTENT {
        return headers
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.rsplit('/').next())
            .and_then(|total| total.parse().ok());
    }

    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|length| length + start)
}

impl Read for HttpStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.length.is_some_and(|length| self.position >= length) {
                return Ok(0);
            }

            if self.reader.is_none() {
                self.reconnect()?;
            }

            let reader = self.reader.as_mut().expect("reader was just connected");

            if !reader.current.is_empty() {
                let count = reader.current.len().min(buffer.len());
                buffer[..count].copy_from_slice(&reader.current[..count]);
                reader.current  = reader.current.slice(count..);
                self.position  += count as u64;
                self.retries    = 0;
                return Ok(count);
            }

            match reader.receiver.blocking_recv() {
                Some(Ok(chunk)) => reader.current = chunk,
                Some(Err(error)) => {
                    self.reader = None;

                    if !self.seekable || self.retries >= MAX_RETRIES {
                        return Err(io::Error::other(error));
                    }

                    self.retries += 1;
                }
                None => {
                    self.reader = None;

                    if self.length.is_none_or(|length| self.position >= length) || !self.seekable {
                        return Ok(0);
                    }

                    if self.retries >= MAX_RETRIES {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended early"));
                    }

                    self.retries += 1;
                }
            }
        }
    }
}

impl Seek for HttpStream {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let destination = match target {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(delta) => self.position as i128 + delta as i128,
            SeekFrom::End(delta) => {
                let length = self.length.ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "unknown stream length"))?;
                length as i128 + delta as i128
            }
        };

        if destination < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }

        let destination = destination as u64;

        if destination == self.position {
            return Ok(destination);
        }

        if destination > self.position
            && let Some(reader) = self.reader.as_mut()
            && destination - self.position <= reader.current.len() as u64
        {
            let skip       = (destination - self.position) as usize;
            reader.current = reader.current.slice(skip..);
            self.position  = destination;
            return Ok(destination);
        }

        if !self.seekable {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "stream is not seekable"));
        }

        self.reader   = None;
        self.position = destination;
        Ok(destination)
    }
}

impl MediaSource for HttpStream {
    fn is_seekable(&self) -> bool {
        self.seekable && self.length.is_some()
    }

    fn byte_len(&self) -> Option<u64> {
        self.length
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::HttpSettings;

    #[test]
    fn buffer_duration_controls_prefetch_channel_capacity() {
        assert_eq!(prefetch_chunks_for(-100), 1);
        assert_eq!(prefetch_chunks_for(0), 1);
        assert_eq!(prefetch_chunks_for(10), prefetch_chunks_for(40));
        assert_eq!(prefetch_chunks_for(400), 64);
        assert_eq!(prefetch_chunks_for(800), 128);

        let small = HttpClients::new(
            HttpSettings { proxy: None, connect_timeout: Duration::from_secs(5), read_timeout: Duration::from_secs(5), buffer_duration_ms: 40 },
            None,
        )
        .unwrap();

        let large = HttpClients::new(
            HttpSettings { proxy: None, connect_timeout: Duration::from_secs(5), read_timeout: Duration::from_secs(5), buffer_duration_ms: 800 },
            None,
        )
        .unwrap();

        let (small_tx, _) = mpsc::channel::<Result<Bytes, SourceError>>(small.prefetch_chunks());
        let (large_tx, _) = mpsc::channel::<Result<Bytes, SourceError>>(large.prefetch_chunks());
        assert_eq!(small_tx.max_capacity(), 6);
        assert_eq!(large_tx.max_capacity(), 128);
    }
}
