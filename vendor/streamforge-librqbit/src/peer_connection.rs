// Modified by CrabServer. See PATCH.md for MSE and bounded upload queues.
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{Error, Result, session::CheckedIncomingConnection, stream_connect::ConnectionKind};
use buffers::{ByteBuf, ByteBufOwned};
use futures::TryFutureExt;
use librqbit_core::{
    hash_id::Id20,
    lengths::{ChunkInfo, ValidPieceIndex},
    peer_id::try_decode_peer_id,
};
use parking_lot::{Mutex, RwLock};
use peer_binary_protocol::{
    Handshake, MAX_MSG_LEN, Message, Request,
    extended::{
        ExtendedMessage, PeerExtendedMessageIds, handshake::ExtendedHandshake,
        ut_metadata::UtMetadata, ut_pex::UtPex,
    },
    serialize_piece_preamble,
};
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{Instrument, debug, trace, trace_span};

use crate::{
    read_buf::ReadBuf,
    spawn_utils::BlockingSpawner,
    stream_connect::{PeerRoute, PeerSocket, StreamConnector},
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectoredIntoCompat,
};

pub trait PeerConnectionHandler {
    fn idle_stream_peer(&self) -> bool {
        false
    }

    fn on_connected(&self, _connection_time: Duration) {}
    fn should_send_bitfield(&self) -> bool;
    fn serialize_bitfield_message_to_buf(&self, buf: &mut [u8]) -> anyhow::Result<usize>;
    fn on_handshake(&self, handshake: Handshake, ckind: ConnectionKind) -> anyhow::Result<()>;
    fn on_extended_handshake(
        &self,
        extended_handshake: &ExtendedHandshake<ByteBuf>,
    ) -> anyhow::Result<()>;
    async fn on_received_message(&self, msg: Message<'_>) -> anyhow::Result<()>;
    fn should_transmit_have(&self, id: ValidPieceIndex) -> bool;
    fn on_uploaded_bytes(&self, bytes: u32);
    fn read_chunk(&self, chunk: &ChunkInfo, buf: &mut [u8]) -> anyhow::Result<()>;
    fn update_my_extended_handshake(
        &self,
        _handshake: &mut ExtendedHandshake<ByteBuf>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn client_name_and_version(&self) -> &str {
        crate::client_name_and_version()
    }
}

/// The writer and the scheduler race to take a queued request. A cancel
/// that wins suppresses both wire messages. Otherwise the writer has
/// committed to the request and a normal Cancel must follow it in FIFO order.
#[derive(Clone, Debug)]
pub struct RequestTicket(Arc<AtomicBool>);

impl RequestTicket {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    pub(crate) fn queued(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn take(&self) -> bool {
        self.0.swap(false, Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub enum WriterRequest {
    Message(Message<'static>),
    Request(Request, Option<RequestTicket>),
    UtMetadata(UtMetadata<ByteBufOwned>),
    UtPex(UtPex<ByteBufOwned>),
    ReadChunkRequest(ChunkInfo, tokio::sync::OwnedSemaphorePermit),
    Disconnect(anyhow::Result<()>),
}

#[serde_as]
#[derive(Default, Debug, Copy, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct PeerConnectionOptions {
    #[serde_as(as = "Option<serde_with::DurationSeconds>")]
    pub connect_timeout: Option<Duration>,

    #[serde_as(as = "Option<serde_with::DurationSeconds>")]
    pub read_write_timeout: Option<Duration>,

    #[serde_as(as = "Option<serde_with::DurationSeconds>")]
    pub keep_alive_interval: Option<Duration>,

    /// The most chunk requests to keep outstanding per peer (default 128, and
    /// never more than the peer's reqq). A newly needed piece, such as the
    /// one at a stream's read position after a seek, is requested only after
    /// those, so a smaller window makes streams react faster to seeks.
    pub max_request_window: Option<usize>,
}

pub(crate) struct PeerConnection<H> {
    handler: H,
    addr: SocketAddr,
    info_hash: Id20,
    peer_id: Id20,
    options: PeerConnectionOptions,
    spawner: BlockingSpawner,
    connector: Arc<StreamConnector>,
}

#[cfg(not(feature = "miri"))]
pub(crate) async fn with_timeout<T>(
    name: &'static str,
    timeout_value: Duration,
    fut: impl std::future::Future<Output = Result<T>>,
) -> crate::Result<T> {
    match timeout(timeout_value, fut).await {
        Ok(v) => v,
        Err(_) => Err(Error::Timeout(name)),
    }
}

#[cfg(feature = "miri")]
pub(crate) async fn with_timeout<T>(
    _name: &'static str,
    _timeout_value: Duration,
    fut: impl std::future::Future<Output = Result<T>>,
) -> crate::Result<T> {
    fut.await
}

struct OutgoingHandshake {
    kind: ConnectionKind,
    read: BoxAsyncReadVectored,
    write: BoxAsyncWrite,
    read_buf: ReadBuf,
    handshake: Handshake,
    connect_time: Duration,
}

// An unanswered handshake may be retried once on a fresh socket. Keep
// the first attempt alive in case a slow peer is about to respond.
const HANDSHAKE_RETRY_DELAY: Duration = Duration::from_secs(2);
const HANDSHAKE_RETRY_TIMEOUT: Duration = Duration::from_secs(3);

// Some seeds temporarily refuse our IP if a second handshake is abandoned.
// Measure silence between steps, not the sum of several network round trips.
const UTP_FALLBACK_DELAY: Duration = Duration::from_millis(750);

struct HandshakeAttempt {
    started: Instant,
    last_progress: Mutex<Instant>,
}

impl HandshakeAttempt {
    fn new() -> Self {
        let started = Instant::now();
        Self {
            started,
            last_progress: Mutex::new(started),
        }
    }

    fn advance(&self) {
        *self.last_progress.lock() = Instant::now();
    }

    async fn wait_for_silence(&self, delay: Duration) {
        loop {
            let deadline = *self.last_progress.lock() + delay;
            if deadline <= Instant::now() {
                return;
            }
            sleep_until(deadline).await;
        }
    }
}

// Peers that require MSE can start negotiating as soon as TCP connects.
// Sending the ordinary header first to such a peer spoils the exchange and
// the peer may reject further connections. Keep any early bytes for the
// selected handshake. Idle sockets retain their native vectored reader.
pub(crate) async fn peer_greeting(
    mut read: BoxAsyncReadVectored,
    wait: Duration,
) -> Result<(BoxAsyncReadVectored, Option<bool>)> {
    use tokio::io::AsyncReadExt;

    const PREFIX: &[u8] = b"\x13BitTorrent protocol";
    let mut bytes = [0; PREFIX.len()];
    let mut len = 0;
    let inspect = async {
        while len < bytes.len() && PREFIX.starts_with(&bytes[..len]) {
            let n = read
                .read(&mut bytes[len..])
                .await
                .map_err(Error::ReadHandshake)?;
            if n == 0 {
                return Err(Error::PeerDisconnectedReadingHandshake);
            }
            len += n;
        }
        Ok(())
    };
    if let Ok(result) = timeout(wait, inspect).await {
        result?;
    }
    if len == 0 {
        return Ok((read, None));
    }

    let expects_mse = !PREFIX.starts_with(&bytes[..len]);
    let replay = std::io::Cursor::new(bytes).take(len as u64).chain(read);
    Ok((Box::new(replay.into_vectored_compat()), Some(expects_mse)))
}

struct ManagePeerArgs {
    handshake_supports_extended: bool,
    read_buf: ReadBuf,
    write_buf: Box<[u8; MAX_MSG_LEN]>,
    read: BoxAsyncReadVectored,
    write: BoxAsyncWrite,
    outgoing_chan: tokio::sync::mpsc::UnboundedReceiver<WriterRequest>,
    have_broadcast: tokio::sync::broadcast::Receiver<ValidPieceIndex>,
}

impl<H: PeerConnectionHandler> PeerConnection<H> {
    pub fn new(
        addr: SocketAddr,
        info_hash: Id20,
        peer_id: Id20,
        handler: H,
        options: Option<PeerConnectionOptions>,
        spawner: BlockingSpawner,
        connector: Arc<StreamConnector>,
    ) -> Self {
        PeerConnection {
            handler,
            addr,
            info_hash,
            peer_id,
            spawner,
            options: options.unwrap_or_default(),
            connector,
        }
    }

    // By the time this is called:
    // read_buf should start with valuable data. The handshake should be removed from it.
    pub async fn manage_peer_incoming(
        &self,
        outgoing_chan: tokio::sync::mpsc::UnboundedReceiver<WriterRequest>,
        mut incoming: CheckedIncomingConnection,
        have_broadcast: tokio::sync::broadcast::Receiver<ValidPieceIndex>,
    ) -> Result<()> {
        use tokio::io::AsyncWriteExt;

        let rwtimeout = self
            .options
            .read_write_timeout
            .unwrap_or_else(|| Duration::from_secs(10));

        if incoming.handshake.info_hash != self.info_hash {
            return Err(Error::WrongInfoHash);
        }

        if incoming.handshake.peer_id == self.peer_id {
            return Err(Error::ConnectingToOurselves);
        }

        trace!(
            "incoming connection: id={:?}",
            try_decode_peer_id(incoming.handshake.peer_id)
        );

        let mut write_buf = Box::new([0u8; MAX_MSG_LEN]);
        let my_handshake = Handshake::new(self.info_hash, self.peer_id);
        let hlen = my_handshake.serialize_unchecked_len(&mut *write_buf);
        with_timeout(
            "writing handshake",
            rwtimeout,
            incoming
                .writer
                .write_all(&write_buf[..hlen])
                .map_err(Error::WriteHandshake),
        )
        .await?;

        // What the peer supports is in the peer's handshake, not in ours.
        let handshake_supports_extended = incoming.handshake.supports_extended();

        self.handler
            .on_handshake(incoming.handshake, incoming.kind)
            .map_err(Error::Anyhow)?;

        self.manage_peer(ManagePeerArgs {
            handshake_supports_extended,
            read_buf: incoming.read_buf,
            write_buf,
            read: incoming.reader,
            write: incoming.writer,
            outgoing_chan,
            have_broadcast,
        })
        .await
    }

    async fn connect(&self, kind: ConnectionKind) -> Result<PeerSocket> {
        let timeout = self
            .options
            .connect_timeout
            .unwrap_or(Duration::from_secs(10));
        with_timeout(
            "connecting",
            timeout,
            self.connector.connect(kind, self.addr),
        )
        .await
    }

    async fn outgoing_handshake(
        &self,
        (kind, mut read, mut write): PeerSocket,
        use_mse: bool,
        timeout: Duration,
        attempt: &HandshakeAttempt,
    ) -> Result<OutgoingHandshake> {
        use tokio::io::AsyncWriteExt;

        if use_mse {
            (read, write) = with_timeout(
                "negotiating peer encryption",
                timeout,
                crate::mse::initiate(
                    read,
                    write,
                    self.info_hash,
                    self.connector.force_encryption,
                    || attempt.advance(),
                )
                .map_err(Error::Anyhow),
            )
            .await?;
            attempt.advance();
        }
        let connect_time = attempt.started.elapsed();
        let mut bytes = [0; 68];
        let request = Handshake::new(self.info_hash, self.peer_id);
        let len = request.serialize_unchecked_len(&mut bytes);
        with_timeout(
            "writing handshake",
            timeout,
            write
                .write_all(&bytes[..len])
                .map_err(Error::WriteHandshake),
        )
        .await?;

        let mut read_buf = ReadBuf::new();
        let handshake = read_buf.read_handshake(&mut read, timeout).await?;
        if handshake.info_hash != self.info_hash {
            return Err(Error::WrongInfoHash);
        }
        if handshake.peer_id == self.peer_id {
            return Err(Error::ConnectingToOurselves);
        }

        Ok(OutgoingHandshake {
            kind,
            read,
            write,
            read_buf,
            handshake,
            connect_time,
        })
    }

    async fn retry_handshake(
        &self,
        kind: ConnectionKind,
        use_mse: bool,
        attempt: &HandshakeAttempt,
    ) -> Result<OutgoingHandshake> {
        let _slot = self.connector.handshake_retries.acquire().await?;
        // Waiting for a slot counts towards the overall deadline, but does
        // not reduce the time available to this individual attempt.
        with_timeout("handshake retry", HANDSHAKE_RETRY_TIMEOUT, async {
            let socket = self.connect(kind).await?;
            self.outgoing_handshake(socket, use_mse, HANDSHAKE_RETRY_TIMEOUT, attempt)
                .await
        })
        .await
    }

    async fn open_transport(
        &self,
        kind: ConnectionKind,
        timeout: Duration,
        attempt: &HandshakeAttempt,
    ) -> Result<OutgoingHandshake> {
        let socket = self.connect(kind).await?;
        attempt.advance();
        if self.connector.force_encryption {
            return self
                .outgoing_handshake(socket, true, timeout, attempt)
                .await;
        }

        // Honor an eager peer's greeting on the existing socket, including
        // fragmented ordinary headers. Otherwise use the session preference.
        let (kind, read, write) = socket;
        let grace =
            (attempt.started.elapsed() + Duration::from_millis(10)).min(Duration::from_millis(120));
        let (read, greeting) = peer_greeting(read, grace).await?;
        let socket = (kind, read, write);
        if let Some(use_mse) = greeting {
            attempt.advance();
            return self
                .outgoing_handshake(socket, use_mse, timeout, attempt)
                .await;
        }

        let use_mse = self.connector.prefer_encryption;
        let first = self.outgoing_handshake(socket, use_mse, timeout, attempt);
        let retry = self.retry_handshake(kind, !use_mse, attempt);
        tokio::pin!(first, retry);
        with_timeout("peer handshake", timeout, async {
            // Both branches share one pinned retry. If the first socket closes
            // mid-probe, continue that probe instead of opening a third socket.
            tokio::select! {
                biased;
                result = &mut first => match result {
                    Err(Error::PeerDisconnectedReadingHandshake
                        | Error::DeserializeHandshake(_)
                        | Error::ReadHandshake(_)
                        | Error::WriteHandshake(_)
                        | Error::Anyhow(_)) => retry.await,
                    other => other,
                },
                result = async {
                    attempt.wait_for_silence(HANDSHAKE_RETRY_DELAY).await;
                    (&mut retry).await
                } => match result {
                    Ok(peer) => Ok(peer),
                    Err(_) => first.await,
                },
            }
        })
        .await
    }

    async fn open_peer(&self) -> Result<OutgoingHandshake> {
        let primary = HandshakeAttempt::new();
        let timeout = self
            .options
            .read_write_timeout
            .unwrap_or(Duration::from_secs(10));
        match self.connector.route(self.info_hash.0, self.addr)? {
            PeerRoute::WebRtc(socket) => {
                // A WebRTC address represents one already open data channel.
                self.outgoing_handshake(socket, self.connector.force_encryption, timeout, &primary)
                    .await
            }
            PeerRoute::Single(kind) => self.open_transport(kind, timeout, &primary).await,
            PeerRoute::TcpAndUtp => {
                // A successful connect() can still lead to a silent socket.
                // Keep both attempts eligible until a BitTorrent handshake succeeds.
                let tcp = self.open_transport(ConnectionKind::Tcp, timeout, &primary);
                let utp = async {
                    self.open_transport(ConnectionKind::Utp, timeout, &HandshakeAttempt::new())
                        .await
                };
                tokio::pin!(tcp, utp);
                tokio::select! {
                    biased;
                    result = &mut tcp => match result {
                        Ok(peer) => Ok(peer),
                        Err(error) => {
                            debug!(?error, "TCP handshake failed, trying uTP");
                            utp.await
                        }
                    },
                    result = async {
                        primary.wait_for_silence(UTP_FALLBACK_DELAY).await;
                        (&mut utp).await
                    } => match result {
                        Ok(peer) => Ok(peer),
                        Err(_) => tcp.await,
                    },
                }
            }
        }
    }

    pub async fn manage_peer_outgoing(
        &self,
        outgoing_chan: tokio::sync::mpsc::UnboundedReceiver<WriterRequest>,
        have_broadcast: tokio::sync::broadcast::Receiver<ValidPieceIndex>,
    ) -> Result<()> {
        let peer = self.open_peer().await?;
        let kind = peer.kind;
        async move {
            trace!(
                peer_id=?peer.handshake.peer_id,
                decoded_id=?try_decode_peer_id(peer.handshake.peer_id),
                "connected",
            );
            let handshake_supports_extended = peer.handshake.supports_extended();
            self.handler.on_connected(peer.connect_time);
            self.handler
                .on_handshake(peer.handshake, kind)
                .map_err(Error::Anyhow)?;

            self.manage_peer(ManagePeerArgs {
                handshake_supports_extended,
                read_buf: peer.read_buf,
                write_buf: Box::new([0u8; MAX_MSG_LEN]),
                read: peer.read,
                write: peer.write,
                outgoing_chan,
                have_broadcast,
            })
            .await
        }
        .instrument(trace_span!("", kind=%kind))
        .await
    }

    async fn manage_peer(&self, args: ManagePeerArgs) -> Result<()> {
        let ManagePeerArgs {
            handshake_supports_extended,
            mut read_buf,
            mut write_buf,
            mut read,
            mut write,
            mut outgoing_chan,
            mut have_broadcast,
        } = args;

        use tokio::io::AsyncWriteExt;

        let rwtimeout = self
            .options
            .read_write_timeout
            .unwrap_or_else(|| Duration::from_secs(10));

        let extended_handshake: RwLock<Option<PeerExtendedMessageIds>> = RwLock::new(None);
        let extended_handshake_ref = &extended_handshake;
        let supports_extended = handshake_supports_extended;

        if supports_extended {
            let mut my_extended = ExtendedHandshake::new();
            my_extended.v = Some(ByteBuf(self.handler.client_name_and_version().as_bytes()));
            my_extended.yourip = Some(self.addr.ip().into());
            self.handler
                .update_my_extended_handshake(&mut my_extended)
                .map_err(Error::Anyhow)?;
            let my_extended = Message::Extended(ExtendedMessage::Handshake(my_extended));
            trace!("sending extended handshake: {:?}", &my_extended);
            let esz = my_extended.serialize(&mut *write_buf, &Default::default)?;
            with_timeout(
                "writing extended handshake",
                rwtimeout,
                write.write_all(&write_buf[..esz]).map_err(Error::Write),
            )
            .await?;
        }

        let writer = async move {
            let keep_alive_interval = self
                .options
                .keep_alive_interval
                .unwrap_or_else(|| Duration::from_secs(120));

            if self.handler.should_send_bitfield() {
                let len = self
                    .handler
                    .serialize_bitfield_message_to_buf(&mut *write_buf)
                    .map_err(Error::Anyhow)?;
                with_timeout(
                    "writing bitfield",
                    rwtimeout,
                    write.write_all(&write_buf[..len]).map_err(Error::Write),
                )
                .await?;
                trace!("sent bitfield");
            }

            let len = Message::Unchoke.serialize(&mut *write_buf, &Default::default)?;
            with_timeout(
                "writing",
                rwtimeout,
                write.write_all(&write_buf[..len]).map_err(Error::Write),
            )
            .await?;
            trace!("sent unchoke");

            let mut broadcast_closed = false;
            let mut pending = None;

            loop {
                let req = loop {
                    if let Some(req) = pending.take() {
                        break req;
                    }
                    break tokio::select! {
                        r = have_broadcast.recv(), if !broadcast_closed => match r {
                            Ok(id) => {
                                if self.handler.should_transmit_have(id) {
                                     WriterRequest::Message(Message::Have(id.get()))
                                } else {
                                    continue
                                }
                            },
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                broadcast_closed = true;
                                debug!("broadcast channel closed, will not poll it anymore");
                                continue
                            },
                            _ => continue
                        },
                        r = timeout(keep_alive_interval, outgoing_chan.recv()) => match r {
                            Ok(Some(msg)) => msg,
                            Ok(None) => {
                                return Err(Error::TorrentIsNotLive);
                            }
                            Err(_) => WriterRequest::Message(Message::KeepAlive),
                        }
                    };
                };

                tokio::task::consume_budget().await;

                let mut uploaded_add = None;

                trace!("about to send: {:?}", &req);
                let ext_msg_ids = &|| {
                    extended_handshake_ref
                        .read()
                        .as_ref()
                        .map(|e| *e)
                        .unwrap_or_default()
                };

                let len = match req {
                    WriterRequest::Request(request, ticket) => {
                        // Coalesce only requests already available. Never wait
                        // for another block, or pass a queued cancel or choke.
                        if ticket.is_some_and(|ticket| !ticket.take()) {
                            continue;
                        }
                        let mut len =
                            Message::Request(request).serialize(&mut *write_buf, ext_msg_ids)?;
                        for _ in 1..64 {
                            match outgoing_chan.try_recv() {
                                Ok(WriterRequest::Request(next, ticket)) => {
                                    if ticket.is_none_or(|ticket| ticket.take()) {
                                        len += Message::Request(next)
                                            .serialize(&mut write_buf[len..], ext_msg_ids)?;
                                    }
                                }
                                Ok(other) => {
                                    pending = Some(other);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        len
                    }
                    WriterRequest::Message(msg) => msg.serialize(&mut *write_buf, ext_msg_ids)?,
                    WriterRequest::UtMetadata(utm) => {
                        Message::Extended(ExtendedMessage::UtMetadata(utm.as_borrowed()))
                            .serialize(&mut *write_buf, ext_msg_ids)?
                    }
                    WriterRequest::UtPex(ut_pex) => {
                        Message::Extended(ExtendedMessage::UtPex(ut_pex.as_borrowed()))
                            .serialize(&mut *write_buf, ext_msg_ids)?
                    }
                    WriterRequest::ReadChunkRequest(chunk, _slot) => {
                        #[allow(unused_mut)]
                        let mut skip_reading_for_e2e_tests = false;

                        #[cfg(test)]
                        {
                            use tracing::warn;
                            // This is poor-mans fault injection for running e2e tests.
                            use crate::tests::test_util::TestPeerMetadata;
                            let tpm = TestPeerMetadata::from_peer_id(self.peer_id);
                            use rand::RngExt;
                            if rand::rng().random_bool(tpm.disconnect_probability()) {
                                return Err(Error::TestDisconnect);
                            }

                            #[allow(clippy::cast_possible_truncation)]
                            let sleep_ms = (rand::rng().random::<f64>()
                                * (tpm.max_random_sleep_ms as f64))
                                as u64;
                            if sleep_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                            }

                            if rand::rng().random_bool(tpm.bad_data_probability()) {
                                warn!(
                                    "will NOT actually read the data to simulate a malicious peer that sends garbage"
                                );
                                write_buf.fill(0);
                                skip_reading_for_e2e_tests = true;
                            }
                        }

                        // this whole section is an optimization
                        let preamble_len = serialize_piece_preamble(&chunk, &mut *write_buf);
                        let full_len = preamble_len + chunk.size as usize;
                        if !skip_reading_for_e2e_tests {
                            self.spawner
                                .block_in_place_with_semaphore(|| {
                                    self.handler
                                        .read_chunk(&chunk, &mut write_buf[preamble_len..full_len])
                                })
                                .await
                                .map_err(Error::ReadChunk)?;
                        }

                        uploaded_add = Some(chunk.size);
                        full_len
                    }
                    WriterRequest::Disconnect(res) => {
                        trace!("disconnect requested, closing writer");
                        match res {
                            Ok(()) => return Err(Error::Disconnect),
                            Err(e) => return Err(Error::DisconnectWithSource(e)),
                        }
                    }
                };

                with_timeout(
                    "writing",
                    rwtimeout,
                    write.write_all(&write_buf[..len]).map_err(Error::Write),
                )
                .await?;

                if let Some(uploaded_add) = uploaded_add {
                    self.handler.on_uploaded_bytes(uploaded_add)
                }
            }

            // For type inference.
            #[allow(unreachable_code)]
            Ok::<_, Error>(())
        };

        let reader = async move {
            let mut quiet = Duration::ZERO;
            loop {
                let message = match read_buf.read_message(&mut read, rwtimeout).await {
                    Ok(message) => message,
                    Err(error @ Error::Timeout("reading")) => {
                        // A productive seed owes no reply while the playback
                        // window is full. Recheck demand every normal timeout,
                        // allowing one ordinary two-minute keep-alive interval.
                        quiet = quiet.saturating_add(rwtimeout);
                        if quiet >= Duration::from_secs(150)
                            || !read_buf.is_empty()
                            || !self.handler.idle_stream_peer()
                        {
                            return Err(error);
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                quiet = Duration::ZERO;
                trace!("received: {:?}", &message);

                tokio::task::consume_budget().await;

                if let Message::Extended(ExtendedMessage::Handshake(h)) = &message {
                    *extended_handshake_ref.write() = Some(h.peer_extended_messages());
                    self.handler
                        .on_extended_handshake(h)
                        .map_err(Error::Anyhow)?;
                } else {
                    self.handler
                        .on_received_message(message)
                        .await
                        .map_err(Error::Anyhow)?;
                }
            }

            // For type inference.
            #[allow(unreachable_code)]
            Ok::<_, Error>(())
        };

        tokio::select! {
            r = reader => {
                if let Err(e) = r.as_ref() {
                    trace!("reader finished with error: {e:#}");
                } else {
                    trace!("reader finished without error");
                }
                r
            }
            r = writer => {
                if let Err(e) = r.as_ref() {
                    trace!("writer finished with error: {e:#}");
                } else {
                    trace!("writer finished without error");
                }
                r
            }
        }
    }
}
