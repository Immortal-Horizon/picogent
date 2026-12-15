//! Bounded multiplexing for AppContainer egress over inherited anonymous pipes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const MAX_STREAMS: usize = 64;
const MAX_DATA_BYTES: usize = 16 * 1024;
const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const STREAM_QUEUE_DEPTH: usize = 8;
const FRAME_QUEUE_DEPTH: usize = 32;
const HEADER_BYTES: usize = 13;

#[derive(Clone, Copy)]
enum Role {
    Client,
    Server,
}

enum Frame {
    Open { id: u64 },
    Data { id: u64, bytes: Vec<u8> },
    Fin { id: u64 },
}

struct StreamState {
    inbound: Option<mpsc::Sender<Vec<u8>>>,
    remote_fin: bool,
    local_fin: bool,
}

/// One side of the inherited-pipe transport. A client opens logical TCP byte
/// streams; a server accepts them and lets the daemon broker each destination.
pub(crate) struct WorkerPipeMux {
    role: Role,
    outgoing: mpsc::Sender<Frame>,
    streams: Arc<Mutex<HashMap<u64, StreamState>>>,
    next_id: u64,
    accepted: mpsc::Receiver<Result<DuplexStream, String>>,
    _reader: JoinHandle<()>,
    _writer: JoinHandle<()>,
}

impl WorkerPipeMux {
    pub(crate) fn client<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::new(reader, writer, Role::Client)
    }

    pub(crate) fn server<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::new(reader, writer, Role::Server)
    }

    fn new<R, W>(reader: R, writer: W, role: Role) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, mut outgoing_rx) = mpsc::channel(FRAME_QUEUE_DEPTH);
        let mut writer = writer;
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = outgoing_rx.recv().await {
                if write_frame(&mut writer, frame).await.is_err() {
                    break;
                }
            }
        });
        let (accepted_tx, accepted) = mpsc::channel(MAX_STREAMS);
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let reader_streams = Arc::clone(&streams);
        let reader_outgoing = outgoing.clone();
        let reader_task = tokio::spawn(async move {
            let result =
                read_frames(reader, role, reader_outgoing, reader_streams.clone(), accepted_tx)
                    .await;
            if let Err(error) = result {
                tracing::debug!(target: "picogent::worker", %error, "inherited egress pipe closed");
            }
            reader_streams.lock().unwrap_or_else(|error| error.into_inner()).clear();
        });
        Self {
            role,
            outgoing,
            streams,
            next_id: 1,
            accepted,
            _reader: reader_task,
            _writer: writer_task,
        }
    }

    pub(crate) async fn open(&mut self) -> Result<DuplexStream, String> {
        if !matches!(self.role, Role::Client) {
            return Err("only the egress-pipe client can open streams".into());
        }
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or("egress stream ID space exhausted")?;
        let stream = self.install_stream(id)?;
        self.outgoing
            .send(Frame::Open { id })
            .await
            .map_err(|_| "inherited egress pipe is closed".to_owned())?;
        Ok(stream)
    }

    pub(crate) async fn accept(&mut self) -> Result<Option<DuplexStream>, String> {
        if !matches!(self.role, Role::Server) {
            return Err("only the egress-pipe server can accept streams".into());
        }
        match self.accepted.recv().await {
            Some(Ok(stream)) => Ok(Some(stream)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }

    fn install_stream(&self, id: u64) -> Result<DuplexStream, String> {
        let (application, transport) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (transport_reader, transport_writer) = tokio::io::split(transport);
        let (inbound, inbound_rx) = mpsc::channel(STREAM_QUEUE_DEPTH);
        {
            let mut streams = self.streams.lock().unwrap_or_else(|error| error.into_inner());
            if streams.len() >= MAX_STREAMS
                || streams
                    .insert(
                        id,
                        StreamState { inbound: Some(inbound), remote_fin: false, local_fin: false },
                    )
                    .is_some()
            {
                return Err("inherited egress pipe stream limit or identity check failed".into());
            }
        }
        tokio::spawn(write_inbound(inbound_rx, transport_writer));
        let outgoing = self.outgoing.clone();
        let streams = Arc::clone(&self.streams);
        tokio::spawn(async move { read_outbound(id, transport_reader, outgoing, streams).await });
        Ok(application)
    }
}

impl Drop for WorkerPipeMux {
    fn drop(&mut self) {
        self._reader.abort();
        self._writer.abort();
        self.streams.lock().unwrap_or_else(|error| error.into_inner()).clear();
    }
}

async fn read_frames<R>(
    mut reader: R,
    role: Role,
    outgoing: mpsc::Sender<Frame>,
    streams: Arc<Mutex<HashMap<u64, StreamState>>>,
    accepted: mpsc::Sender<Result<DuplexStream, String>>,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
{
    let mut last_remote_id = 0;
    loop {
        let Some(frame) = read_frame(&mut reader).await? else { return Ok(()) };
        match frame {
            Frame::Open { id } if matches!(role, Role::Server) => {
                if id <= last_remote_id {
                    return Err("inherited egress pipe stream IDs are not increasing".into());
                }
                last_remote_id = id;
                let (application, transport) = tokio::io::duplex(STREAM_BUFFER_BYTES);
                let (transport_reader, transport_writer) = tokio::io::split(transport);
                let (inbound, inbound_rx) = mpsc::channel(STREAM_QUEUE_DEPTH);
                {
                    let mut active = streams.lock().unwrap_or_else(|error| error.into_inner());
                    if active.len() >= MAX_STREAMS || active.contains_key(&id) {
                        return Err("inherited egress pipe stream limit exceeded".into());
                    }
                    active.insert(
                        id,
                        StreamState { inbound: Some(inbound), remote_fin: false, local_fin: false },
                    );
                }
                tokio::spawn(write_inbound(inbound_rx, transport_writer));
                let stream_outgoing = outgoing.clone();
                let stream_map = Arc::clone(&streams);
                tokio::spawn(async move {
                    read_outbound(id, transport_reader, stream_outgoing, stream_map).await;
                });
                if accepted.send(Ok(application)).await.is_err() {
                    return Ok(());
                }
            }
            Frame::Open { .. } => {
                return Err("worker attempted to open a broker-side stream".into());
            }
            Frame::Data { id, bytes } => {
                let sender = {
                    let active = streams.lock().unwrap_or_else(|error| error.into_inner());
                    active.get(&id).and_then(|stream| stream.inbound.clone())
                }
                .ok_or_else(|| "data arrived for a closed egress stream".to_owned())?;
                sender
                    .send(bytes)
                    .await
                    .map_err(|_| "egress stream receiver is closed".to_owned())?;
            }
            Frame::Fin { id } => {
                let mut active = streams.lock().unwrap_or_else(|error| error.into_inner());
                let stream = active
                    .get_mut(&id)
                    .ok_or_else(|| "close arrived for an unknown egress stream".to_owned())?;
                if stream.remote_fin {
                    return Err("duplicate egress stream close".into());
                }
                stream.remote_fin = true;
                stream.inbound.take();
                if stream.local_fin {
                    active.remove(&id);
                }
            }
        }
    }
}

async fn write_inbound<W>(mut incoming: mpsc::Receiver<Vec<u8>>, mut writer: W)
where
    W: AsyncWrite + Unpin,
{
    while let Some(bytes) = incoming.recv().await {
        if writer.write_all(&bytes).await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_outbound<R>(
    id: u64,
    mut reader: R,
    outgoing: mpsc::Sender<Frame>,
    streams: Arc<Mutex<HashMap<u64, StreamState>>>,
) where
    R: AsyncRead + Unpin,
{
    let mut buffer = vec![0; MAX_DATA_BYTES];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                if outgoing.send(Frame::Data { id, bytes: buffer[..count].to_vec() }).await.is_err()
                {
                    return;
                }
            }
        }
    }
    if outgoing.send(Frame::Fin { id }).await.is_err() {
        return;
    }
    let mut active = streams.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(stream) = active.get_mut(&id) {
        stream.local_fin = true;
        if stream.remote_fin {
            active.remove(&id);
        }
    }
}

async fn write_frame<W>(writer: &mut W, frame: Frame) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let (tag, id, payload) = match frame {
        Frame::Open { id } => (1, id, Vec::new()),
        Frame::Data { id, bytes } if !bytes.is_empty() && bytes.len() <= MAX_DATA_BYTES => {
            (2, id, bytes)
        }
        Frame::Data { .. } => return Err("invalid inherited egress data frame size".into()),
        Frame::Fin { id } => (3, id, Vec::new()),
    };
    let length = u32::try_from(payload.len()).map_err(|_| "egress frame is too large")?;
    let mut header = [0; HEADER_BYTES];
    header[0] = tag;
    header[1..9].copy_from_slice(&id.to_be_bytes());
    header[9..13].copy_from_slice(&length.to_be_bytes());
    writer.write_all(&header).await.map_err(|error| error.to_string())?;
    writer.write_all(&payload).await.map_err(|error| error.to_string())?;
    writer.flush().await.map_err(|error| error.to_string())
}

async fn read_frame<R>(reader: &mut R) -> Result<Option<Frame>, String>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0; HEADER_BYTES];
    if reader.read(&mut header[..1]).await.map_err(|error| error.to_string())? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await.map_err(|error| error.to_string())?;
    let id = u64::from_be_bytes(header[1..9].try_into().map_err(|_| "invalid egress stream ID")?);
    let length =
        u32::from_be_bytes(header[9..13].try_into().map_err(|_| "invalid egress frame length")?)
            as usize;
    let frame = match (header[0], length) {
        (1, 0) => Frame::Open { id },
        (2, length) if (1..=MAX_DATA_BYTES).contains(&length) => {
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
            Frame::Data { id, bytes }
        }
        (3, 0) => Frame::Fin { id },
        _ => return Err("invalid inherited egress frame".into()),
    };
    Ok(Some(frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn multiplexes_streams_and_preserves_half_close() {
        let (client_pipe, server_pipe) = tokio::io::duplex(4096);
        let (client_reader, client_writer) = tokio::io::split(client_pipe);
        let (server_reader, server_writer) = tokio::io::split(server_pipe);
        let mut client = WorkerPipeMux::client(client_reader, client_writer);
        let mut server = WorkerPipeMux::server(server_reader, server_writer);

        let mut first = client.open().await.unwrap();
        let mut second = client.open().await.unwrap();
        let mut server_first = server.accept().await.unwrap().unwrap();
        let mut server_second = server.accept().await.unwrap().unwrap();

        let first_echo = tokio::spawn(async move {
            let mut request = Vec::new();
            server_first.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, b"first");
            server_first.write_all(b"reply one").await.unwrap();
            server_first.shutdown().await.unwrap();
        });
        let second_echo = tokio::spawn(async move {
            let mut request = Vec::new();
            server_second.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, b"second");
            server_second.write_all(b"reply two").await.unwrap();
            server_second.shutdown().await.unwrap();
        });

        first.write_all(b"first").await.unwrap();
        first.shutdown().await.unwrap();
        second.write_all(b"second").await.unwrap();
        second.shutdown().await.unwrap();
        let mut first_reply = Vec::new();
        let mut second_reply = Vec::new();
        first.read_to_end(&mut first_reply).await.unwrap();
        second.read_to_end(&mut second_reply).await.unwrap();
        first_echo.await.unwrap();
        second_echo.await.unwrap();

        assert_eq!(first_reply, b"reply one");
        assert_eq!(second_reply, b"reply two");
    }
}
