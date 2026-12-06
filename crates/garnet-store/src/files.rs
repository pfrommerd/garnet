//! Files of the object store as cursors: a reader from the start, ranged
//! access, and a writer.
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use futures::{AsyncRead, AsyncWrite, TryStreamExt as _, stream};
use garnet_core::{FileReader, FileWriter, MappedFile};
use jj_lib::backend::{BackendError, BackendResult};

use crate::gitfmt::{self, Oid};
use crate::ids::FileId;
use crate::odb::{BlobReader, Odb, OdbResult};

impl MappedFile for BlobReader {
    fn size(&self) -> u64 {
        BlobReader::size(self)
    }
    async fn map(&self, range: Range<u64>) -> io::Result<Vec<Bytes>> {
        self.read_range(range).await.map_err(io::Error::other)
    }
}

/// A stored file read from its start, a bounded batch at a time.
pub struct Reader {
    size: u64,
    position: u64,
    bytes: Pin<Box<dyn AsyncRead + Send>>,
}
impl Reader {
    pub(crate) fn new(blob: BlobReader) -> Self {
        let size = blob.size();
        let batches = stream::try_unfold((blob, 0u64), |(blob, offset)| async move {
            if offset == blob.size() {
                return Ok::<_, io::Error>(None);
            }
            let end = blob.batch_end(offset);
            let parts = blob.read_range(offset..end).await;
            let parts = parts.map_err(io::Error::other)?;
            Ok(Some((stream::iter(parts.into_iter().map(Ok)), (blob, end))))
        });
        Self {
            size,
            position: 0,
            bytes: Box::pin(batches.try_flatten().into_async_read()),
        }
    }
}
impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let read = self.bytes.as_mut().poll_read(cx, buf);
        if let Poll::Ready(Ok(n)) = read {
            self.position += n as u64;
        }
        read
    }
}
impl FileReader for Reader {
    fn size(&self) -> u64 {
        self.size
    }
    fn position(&self) -> u64 {
        self.position
    }
}

/// How much a writer holds before the store has taken it.
const PENDING: usize = 1 << 20;

#[derive(Default)]
struct Pipe {
    bytes: VecDeque<u8>,
    closed: bool,
    reader: Option<Waker>,
}
struct PipeReader(Arc<Mutex<Pipe>>);
impl AsyncRead for PipeReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let mut pipe = self.0.lock().unwrap();
        if pipe.bytes.is_empty() {
            if pipe.closed {
                return Poll::Ready(Ok(0));
            }
            pipe.reader = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = buf.len().min(pipe.bytes.len());
        for (to, from) in buf.iter_mut().zip(pipe.bytes.drain(..n)) {
            *to = from;
        }
        Poll::Ready(Ok(n))
    }
}

type Stored = OdbResult<(Oid, u64)>;

/// A file being stored. The store chunks what it reads, so the writer hands
/// it bytes through a bounded pipe and drives it as they arrive.
pub struct Writer {
    pipe: Arc<Mutex<Pipe>>,
    storing: Option<Pin<Box<dyn Future<Output = Stored> + Send>>>,
    stored: Option<Stored>,
    position: u64,
}
impl Writer {
    pub(crate) fn new(odb: Arc<Odb>, like: Option<Oid>, size: Option<u64>) -> Self {
        let pipe = Arc::new(Mutex::new(Pipe::default()));
        let mut input = PipeReader(pipe.clone());
        let storing = async move {
            match size {
                Some(size) => odb.write_sized_blob(&mut input, size, like.as_ref()).await,
                None => odb.write_blob_from_base(&mut input, like.as_ref()).await,
            }
        };
        Self {
            pipe,
            storing: Some(Box::pin(storing)),
            stored: None,
            position: 0,
        }
    }
    fn drive(&mut self, cx: &mut Context<'_>) {
        if let Some(storing) = &mut self.storing
            && let Poll::Ready(stored) = storing.as_mut().poll(cx)
        {
            self.stored = Some(stored);
            self.storing = None;
        }
    }
    /// Take up to the pipe's capacity from `buf`.
    fn offer(&mut self, buf: &[u8]) -> usize {
        let mut pipe = self.pipe.lock().unwrap();
        let n = buf.len().min(PENDING.saturating_sub(pipe.bytes.len()));
        pipe.bytes.extend(&buf[..n]);
        if n > 0
            && let Some(reader) = pipe.reader.take()
        {
            reader.wake();
        }
        n
    }
}
impl AsyncWrite for Writer {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            let taken = self.offer(buf);
            self.drive(cx);
            if let Some(Err(err)) = &self.stored {
                return Poll::Ready(Err(io::Error::other(err.to_string())));
            }
            if taken > 0 {
                self.position += taken as u64;
                return Poll::Ready(Ok(taken));
            }
            if self.pipe.lock().unwrap().bytes.len() < PENDING {
                continue;
            }
            if self.stored.is_some() {
                return Poll::Ready(Err(io::Error::other("file is longer than announced")));
            }
            // The store is waiting on its own I/O and has registered `cx`.
            return Poll::Pending;
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
impl FileWriter for Writer {
    type Id = FileId;

    fn position(&self) -> u64 {
        self.position
    }
    async fn finish(mut self) -> BackendResult<FileId> {
        {
            let mut pipe = self.pipe.lock().unwrap();
            pipe.closed = true;
            if let Some(reader) = pipe.reader.take() {
                reader.wake();
            }
        }
        let stored = match self.storing.take() {
            Some(storing) => storing.await,
            None => self.stored.take().expect("a finished write has a result"),
        };
        let (oid, size) = stored.map_err(|err| BackendError::WriteObject {
            object_type: "file",
            source: err.into(),
        })?;
        Ok(gitfmt::make_file_id(&oid, size).into())
    }
}
