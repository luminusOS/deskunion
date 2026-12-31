use crate::{ConnectionError, FrontendEvent, FrontendRequest, IpcError};
use std::{
    cmp::min,
    task::{Poll, ready},
    time::Duration,
};

use futures::{Stream, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio_stream::wrappers::LinesStream;

#[cfg(unix)]
use tokio::net::UnixStream;

#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

const FINISH_TIMEOUT: Duration = Duration::from_secs(5);

pub struct AsyncFrontendEventReader {
    #[cfg(unix)]
    lines_stream: LinesStream<BufReader<ReadHalf<UnixStream>>>,
    #[cfg(windows)]
    lines_stream: LinesStream<BufReader<ReadHalf<NamedPipeClient>>>,
}

pub struct AsyncFrontendRequestWriter {
    #[cfg(unix)]
    tx: WriteHalf<UnixStream>,
    #[cfg(windows)]
    tx: WriteHalf<NamedPipeClient>,
}

impl Stream for AsyncFrontendEventReader {
    type Item = Result<FrontendEvent, IpcError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let line = ready!(self.lines_stream.poll_next_unpin(cx));
        let event = line.map(|l| {
            l.map_err(Into::<IpcError>::into)
                .and_then(|l| serde_json::from_str(l.as_str()).map_err(|e| e.into()))
        });
        Poll::Ready(event)
    }
}

impl AsyncFrontendRequestWriter {
    pub async fn request(&mut self, request: FrontendRequest) -> Result<(), IpcError> {
        let mut json = serde_json::to_string(&request).unwrap();
        log::debug!("requesting: {json}");
        json.push('\n');
        self.tx.write_all(json.as_bytes()).await?;
        Ok(())
    }
}

pub async fn connect_async(
    timeout: Option<Duration>,
) -> Result<(AsyncFrontendEventReader, AsyncFrontendRequestWriter), ConnectionError> {
    let stream = if let Some(duration) = timeout {
        tokio::select! {
            s = wait_for_service() => s?,
            _ = tokio::time::sleep(duration) => return Err(ConnectionError::Timeout),
        }
    } else {
        wait_for_service().await?
    };
    Ok(split(stream))
}

pub(crate) fn split(
    #[cfg(unix)] stream: UnixStream,
    #[cfg(windows)] stream: NamedPipeClient,
) -> (AsyncFrontendEventReader, AsyncFrontendRequestWriter) {
    let (rx, tx) = tokio::io::split(stream);
    let buf_reader = BufReader::new(rx);
    let lines = buf_reader.lines();
    let lines_stream = LinesStream::new(lines);
    let reader = AsyncFrontendEventReader { lines_stream };
    let writer = AsyncFrontendRequestWriter { tx };
    (reader, writer)
}

/// Closes the connection after the service has processed all sent requests.
///
/// On Unix, half-closing the write side (`shutdown`) triggers EOF on the
/// daemon's read loop, which drops its write half once every queued request has
/// been read. On Windows, named pipes have no half-close (`poll_shutdown` only
/// flushes), so we send a unique `Flush(token)` barrier and drain events until
/// the matching `Flushed(token)` arrives, proving the daemon has processed
/// every preceding FIFO request before closing the pipe.
pub async fn finish(
    mut reader: AsyncFrontendEventReader,
    mut writer: AsyncFrontendRequestWriter,
) -> Result<(), ConnectionError> {
    #[cfg(unix)]
    {
        writer.tx.shutdown().await?;
        let closed = async {
            while let Some(line) = reader.lines_stream.next().await {
                line?;
            }
            Ok(())
        };
        tokio::select! {
            r = closed => r,
            _ = tokio::time::sleep(FINISH_TIMEOUT) => Err(ConnectionError::Timeout),
        }
    }
    #[cfg(windows)]
    {
        static NEXT_FLUSH_TOKEN: AtomicU64 = AtomicU64::new(1);
        let token = ((std::process::id() as u64) << 32)
            | (NEXT_FLUSH_TOKEN.fetch_add(1, Ordering::Relaxed) & 0xffff_ffff);
        let barrier = async {
            writer
                .request(FrontendRequest::Flush(token))
                .await
                .map_err(|e| match e {
                    IpcError::Io(io) => ConnectionError::Io(io),
                    other => ConnectionError::Io(std::io::Error::other(other.to_string())),
                })?;
            writer.tx.flush().await?;
            while let Some(event) = reader.next().await {
                match event {
                    Ok(FrontendEvent::Flushed(t)) if t == token => return Ok(()),
                    Ok(_) => continue,
                    Err(IpcError::Io(io)) => return Err(ConnectionError::Io(io)),
                    Err(other) => {
                        return Err(ConnectionError::Io(std::io::Error::other(
                            other.to_string(),
                        )));
                    }
                }
            }
            Ok(())
        };
        tokio::select! {
            r = barrier => r,
            _ = tokio::time::sleep(FINISH_TIMEOUT) => Err(ConnectionError::Timeout),
        }
    }
}

/// wait for the deskunion socket to come online
#[cfg(unix)]
async fn wait_for_service() -> Result<UnixStream, ConnectionError> {
    let socket_path = crate::default_socket_path()?;
    let mut duration = Duration::from_millis(10);
    loop {
        if let Ok(stream) = UnixStream::connect(&socket_path).await {
            break Ok(stream);
        }
        // a signaling mechanism or inotify could be used to
        // improve this
        tokio::time::sleep(exponential_back_off(&mut duration)).await;
    }
}

#[cfg(windows)]
async fn wait_for_service() -> Result<NamedPipeClient, ConnectionError> {
    let mut duration = Duration::from_millis(10);
    loop {
        // this also covers ERROR_PIPE_BUSY: every instance is taken, so
        // back off until the daemon has created a fresh one
        if let Ok(stream) = ClientOptions::new().open(crate::DESKUNION_PIPE_NAME) {
            break Ok(stream);
        }
        tokio::time::sleep(exponential_back_off(&mut duration)).await;
    }
}

fn exponential_back_off(duration: &mut Duration) -> Duration {
    let new = duration.saturating_mul(2);
    *duration = min(new, Duration::from_secs(1));
    *duration
}
