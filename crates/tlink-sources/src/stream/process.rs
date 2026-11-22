use std::io::{self, Read, Seek, SeekFrom};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};
use symphonia::core::io::MediaSource;
use tracing::{debug, warn};

use crate::SourceError;

const CHUNK: usize = 64 * 1024;

#[derive(Default)]
struct Buffer {
    data:  Vec<u8>,
    done:  bool,
    error: Option<String>,
}

struct Shared {
    buffer:  Mutex<Buffer>,
    ready:   Condvar,
    child:   Mutex<Option<Child>>,
}

pub struct ProcessStream {
    shared:   Arc<Shared>,
    position: u64,
}

impl ProcessStream {
    pub fn spawn(program: &str, args: &[String]) -> Result<Self, SourceError> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| SourceError::Unavailable(format!("cannot run {program}: {error}")))?;

        let mut stdout = child.stdout.take().ok_or_else(|| SourceError::Unavailable(format!("{program} stdout was not captured")))?;
        let mut stderr = child.stderr.take().ok_or_else(|| SourceError::Unavailable(format!("{program} stderr was not captured")))?;

        let shared = Arc::new(Shared { buffer: Mutex::new(Buffer::default()), ready: Condvar::new(), child: Mutex::new(Some(child)) });
        let loader = Arc::clone(&shared);
        let name   = program.to_owned();

        std::thread::Builder::new()
            .name("tlink-process".into())
            .spawn(move || {
                let mut chunk = vec![0u8; CHUNK];

                let failure = loop {
                    match stdout.read(&mut chunk) {
                        Ok(0) => break None,
                        Ok(count) => {
                            loader.buffer.lock().data.extend_from_slice(&chunk[..count]);
                            loader.ready.notify_all();
                        }
                        Err(error) => break Some(format!("reading {name} output failed: {error}")),
                    }
                };

                let mut diagnostics = String::new();

                if let Err(error) = stderr.read_to_string(&mut diagnostics) {
                    debug!(%error, "reading process stderr failed");
                }

                let status = loader.child.lock().take().map(|mut child| child.wait());

                let failure = match (failure, status) {
                    (Some(failure), _) => Some(failure),
                    (None, Some(Ok(status))) if !status.success() => Some(format!("{name} exited with {status}: {}", diagnostics.trim().chars().take(300).collect::<String>())),
                    (None, Some(Err(error))) => Some(format!("waiting for {name} failed: {error}")),
                    (None, _) => None,
                };

                let mut buffer = loader.buffer.lock();

                if let Some(failure) = &failure
                    && buffer.data.is_empty()
                {
                    warn!(failure, "process stream failed");
                }

                buffer.error = failure;
                buffer.done  = true;
                drop(buffer);
                loader.ready.notify_all();
            })
            .map_err(|error| SourceError::Unavailable(format!("cannot spawn process reader: {error}")))?;

        Ok(Self { shared, position: 0 })
    }

    pub fn wait_for_data(&self) -> Result<(), SourceError> {
        let mut buffer = self.shared.buffer.lock();

        while buffer.data.is_empty() && !buffer.done {
            self.shared.ready.wait(&mut buffer);
        }

        match (&buffer.error, buffer.data.is_empty()) {
            (Some(error), true) => Err(SourceError::Unavailable(error.clone())),
            (None, true) => Err(SourceError::Unavailable("process produced no output".into())),
            _ => Ok(()),
        }
    }
}

impl Drop for ProcessStream {
    fn drop(&mut self) {
        if let Some(mut child) = self.shared.child.lock().take()
            && let Err(error) = child.kill()
        {
            debug!(%error, "process already exited");
        }
    }
}

impl Read for ProcessStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut buffer = self.shared.buffer.lock();
        let position   = self.position as usize;

        while buffer.data.len() <= position && !buffer.done {
            self.shared.ready.wait(&mut buffer);
        }

        if buffer.data.len() <= position {
            return match &buffer.error {
                Some(error) => Err(io::Error::other(error.clone())),
                None => Ok(0),
            };
        }

        let count = (buffer.data.len() - position).min(out.len());
        out[..count].copy_from_slice(&buffer.data[position..position + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for ProcessStream {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let destination = match target {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::Current(delta) => self.position as i128 + delta as i128,
            SeekFrom::End(delta) => {
                let mut buffer = self.shared.buffer.lock();

                while !buffer.done {
                    self.shared.ready.wait(&mut buffer);
                }

                buffer.data.len() as i128 + delta as i128
            }
        };

        if destination < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }

        self.position = destination as u64;
        Ok(self.position)
    }
}

impl MediaSource for ProcessStream {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        let buffer = self.shared.buffer.lock();
        buffer.done.then_some(buffer.data.len() as u64)
    }
}
