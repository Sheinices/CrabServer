//! BitTorrent MSE/PE negotiates the peer stream separately from the handshake.
//! Only optional encryption allows a plaintext stream. The legacy DH, SHA-1
//! and RC4 handshake does not authenticate peers.

use std::{
    io,
    pin::Pin,
    sync::LazyLock,
    task::{Context, Poll, ready},
};

use anyhow::{Context as _, Result, bail, ensure};
use librqbit_core::hash_id::Id20;
use num_bigint::BigUint;
use rc4::{KeyInit, Rc4, StreamCipher, consts::U20};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};

use crate::{
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectoredIntoCompat,
};

const WIDTH: usize = 96;
const MAX_PAD: usize = 512;
const PLAINTEXT: u32 = 1;
const RC4: u32 = 2;
const VC: [u8; 8] = [0; 8];
type Secret = [u8; WIDTH];
type Cipher = Rc4<U20>;
type Input = BufReader<BoxAsyncReadVectored>;

static PRIME: LazyLock<BigUint> = LazyLock::new(|| {
    let hex = concat!(
        "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1",
        "29024E088A67CC74020BBEA63B139B22514A08798E3404DD",
        "EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245",
        "E485B576625E7EC6F44C42E9A63A36210000000000090563"
    );
    BigUint::parse_bytes(hex.as_bytes(), 16).expect("MSE prime")
});

fn encode(value: BigUint) -> Secret {
    let bytes = value.to_bytes_be();
    let mut encoded = [0; WIDTH];
    encoded[WIDTH - bytes.len()..].copy_from_slice(&bytes);
    encoded
}

async fn exchange(
    reader: &mut Input,
    writer: &mut BoxAsyncWrite,
    initiator: bool,
) -> Result<Secret> {
    let mut peer = [0; WIDTH];
    if !initiator {
        reader.read_exact(&mut peer[..20]).await?;
        ensure!(&peer[..20] != b"\x13BitTorrent protocol", "MSE required");
        reader.read_exact(&mut peer[20..]).await?;
    }
    let private = BigUint::from_bytes_be(&rand::random::<[u8; 20]>()) + 2u8;
    let public = BigUint::from(2u8).modpow(&private, &PRIME);
    writer.write_all(&encode(public)).await?;
    if initiator {
        reader.read_exact(&mut peer).await?;
    }
    let peer = BigUint::from_bytes_be(&peer);
    ensure!(
        peer > BigUint::from(1u8) && peer < &*PRIME - 1u8,
        "invalid MSE public key"
    );
    Ok(encode(peer.modpow(&private, &PRIME)))
}

fn digest(parts: &[&[u8]]) -> [u8; 20] {
    let mut hash = Sha1::new();
    for part in parts {
        hash.update(part);
    }
    hash.finalize().into()
}

fn cipher(direction: &[u8], secret: &Secret, hash: Id20) -> Cipher {
    let key = digest(&[direction, secret, &hash.0]);
    let mut cipher = Cipher::new(&key.into());
    cipher.apply_keystream(&mut [0; 1024]);
    cipher
}

fn mask_hash(secret: &Secret, value: &mut [u8; 20]) {
    for (byte, mask) in value.iter_mut().zip(digest(&[b"req3", secret])) {
        *byte ^= mask;
    }
}

fn padding() -> Vec<u8> {
    let length = rand::random_range(0..=MAX_PAD);
    let mut bytes = vec![0; length];
    rand::fill(&mut bytes[..]);
    bytes
}

// The other side may pad its public key. Keep any bytes read ahead in the
// same BufReader for the following encrypted handshake and peer messages.
async fn synchronize<const N: usize>(reader: &mut Input, marker: [u8; N]) -> Result<()> {
    let mut window = [0; N];
    reader.read_exact(&mut window).await?;
    for _ in 0..MAX_PAD {
        if window == marker {
            return Ok(());
        }
        window.rotate_left(1);
        window[N - 1] = reader.read_u8().await?;
    }
    ensure!(window == marker, "missing MSE synchronization marker");
    Ok(())
}

async fn read_method(reader: &mut Decrypt) -> Result<u32> {
    let method = reader.read_u32().await?;
    let padding = reader.read_u16().await? as usize;
    ensure!(padding <= MAX_PAD, "excessive MSE padding");
    reader.read_exact(&mut [0; MAX_PAD][..padding]).await?;
    Ok(method)
}

fn supported_methods(force_encryption: bool) -> u32 {
    if force_encryption {
        RC4
    } else {
        PLAINTEXT | RC4
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
enum Payload {
    Plaintext = PLAINTEXT,
    Rc4 = RC4,
}

impl Payload {
    fn select(offered: u32, force_encryption: bool) -> Result<Self> {
        let common = offered & supported_methods(force_encryption);
        // Match TorrServer's preference when both peers allow plaintext.
        if common & PLAINTEXT != 0 {
            Ok(Self::Plaintext)
        } else if common & RC4 != 0 {
            Ok(Self::Rc4)
        } else {
            bail!("no common MSE method")
        }
    }

    fn from_answer(selected: u32, offered: u32) -> Result<Self> {
        // crypto_select must name exactly one of the methods we offered.
        match selected {
            PLAINTEXT if offered & PLAINTEXT != 0 => Ok(Self::Plaintext),
            RC4 if offered & RC4 != 0 => Ok(Self::Rc4),
            _ => bail!("peer selected an unsupported MSE method"),
        }
    }

    async fn reader(self, mut read: Decrypt, initial_len: u16) -> io::Result<BoxAsyncReadVectored> {
        if self == Self::Rc4 {
            return Ok(Box::new(read.into_vectored_compat()));
        }

        // IA belongs to the encrypted offer. Bytes buffered beyond it are
        // already plaintext. Replay both before reading from the socket again.
        let mut prefix = vec![0; usize::from(initial_len)];
        read.read_exact(&mut prefix).await?;
        prefix.extend_from_slice(read.input.buffer());
        let input = read.input.into_inner();
        if prefix.is_empty() {
            return Ok(input);
        }
        Ok(Box::new(
            io::Cursor::new(prefix).chain(input).into_vectored_compat(),
        ))
    }

    fn writer(self, write: BoxAsyncWrite, outgoing: Cipher) -> BoxAsyncWrite {
        match self {
            Self::Plaintext => write,
            Self::Rc4 => Box::new(Encrypt::new(write, outgoing)),
        }
    }
}

pub(crate) async fn initiate(
    read: BoxAsyncReadVectored,
    mut write: BoxAsyncWrite,
    hash: Id20,
    force_encryption: bool,
    on_peer_response: impl FnOnce(),
) -> Result<(BoxAsyncReadVectored, BoxAsyncWrite)> {
    let mut input = BufReader::new(read);
    let secret = exchange(&mut input, &mut write, true).await?;
    on_peer_response();
    let mut request = padding();
    request.extend(digest(&[b"req1", &secret]));
    let mut masked = digest(&[b"req2", &hash.0]);
    mask_hash(&secret, &mut masked);
    request.extend(masked);

    // VC, crypto_provide, zero length PadC and zero length initial payload.
    let offered = supported_methods(force_encryption);
    let mut offer = [0; 16];
    offer[8..12].copy_from_slice(&offered.to_be_bytes());
    let mut outgoing = cipher(b"keyA", &secret, hash);
    outgoing.apply_keystream(&mut offer);
    request.extend(offer);
    write.write_all(&request).await?;

    let mut incoming = cipher(b"keyB", &secret, hash);
    let mut marker = VC;
    incoming.apply_keystream(&mut marker);
    synchronize(&mut input, marker).await?;
    let mut read = Decrypt { input, incoming };
    let selected = Payload::from_answer(read_method(&mut read).await?, offered)?;
    Ok((
        selected.reader(read, 0).await?,
        selected.writer(write, outgoing),
    ))
}

pub(crate) async fn accept(
    read: BoxAsyncReadVectored,
    mut write: BoxAsyncWrite,
    hashes: &[Id20],
    force_encryption: bool,
) -> Result<(BoxAsyncReadVectored, BoxAsyncWrite, Id20)> {
    ensure!(!hashes.is_empty(), "no active torrents");
    let mut input = BufReader::new(read);
    let secret = exchange(&mut input, &mut write, false).await?;
    synchronize(&mut input, digest(&[b"req1", &secret])).await?;

    let mut request = [0; 20];
    input.read_exact(&mut request).await?;
    mask_hash(&secret, &mut request);
    let hash = hashes
        .iter()
        .copied()
        .find(|hash| digest(&[b"req2", &hash.0]) == request)
        .context("unknown MSE torrent")?;

    let mut read = Decrypt {
        input,
        incoming: cipher(b"keyA", &secret, hash),
    };
    let mut verification = [0; 8];
    read.read_exact(&mut verification).await?;
    ensure!(verification == VC, "invalid MSE verification constant");
    let selected = Payload::select(read_method(&mut read).await?, force_encryption)?;
    let initial_len = read.read_u16().await?;
    let read = selected.reader(read, initial_len).await?;

    let mut response = padding();
    let mut answer = [0; 14];
    answer[8..12].copy_from_slice(&(selected as u32).to_be_bytes());
    let mut outgoing = cipher(b"keyB", &secret, hash);
    outgoing.apply_keystream(&mut answer);
    response.extend(answer);
    write.write_all(&response).await?;
    Ok((read, selected.writer(write, outgoing), hash))
}

struct Decrypt {
    input: Input,
    incoming: Cipher,
}

impl AsyncRead for Decrypt {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let start = buf.filled().len();
        ready!(Pin::new(&mut this.input).poll_read(cx, buf))?;
        this.incoming
            .apply_keystream(&mut buf.filled_mut()[start..]);
        Poll::Ready(Ok(()))
    }
}

const WINDOW: usize = 4096;

struct Encrypt {
    output: BoxAsyncWrite,
    outgoing: Cipher,
    mask: [u8; WINDOW],
    consumed: usize,
}

impl Encrypt {
    fn new(output: BoxAsyncWrite, outgoing: Cipher) -> Self {
        Self {
            output,
            outgoing,
            mask: [0; WINDOW],
            consumed: WINDOW,
        }
    }
}

impl AsyncWrite for Encrypt {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // Advance only by the bytes actually accepted by TCP/µTP. A pending
        // write can be cancelled and retried with a different buffer.
        if this.consumed == WINDOW {
            this.mask.fill(0);
            this.outgoing.apply_keystream(&mut this.mask);
            this.consumed = 0;
        }
        let count = input.len().min(WINDOW - this.consumed);
        let mut bytes = [0; WINDOW];
        for (i, byte) in bytes[..count].iter_mut().enumerate() {
            *byte = input[i] ^ this.mask[this.consumed + i];
        }
        let n = ready!(Pin::new(&mut this.output).poll_write(cx, &bytes[..count]))?;
        this.consumed += n;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().output).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().output).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::DuplexStream;

    fn halves(stream: DuplexStream) -> (BoxAsyncReadVectored, BoxAsyncWrite) {
        let (reader, writer) = tokio::io::split(stream);
        (Box::new(reader.into_vectored_compat()), Box::new(writer))
    }

    #[test]
    fn optional_and_required_methods_are_distinct() -> Result<()> {
        let both = supported_methods(false);
        assert_eq!(both, PLAINTEXT | RC4);
        assert_eq!(supported_methods(true), RC4);
        assert_eq!(Payload::select(both, false)?, Payload::Plaintext);
        assert_eq!(Payload::select(PLAINTEXT, false)?, Payload::Plaintext);
        assert_eq!(Payload::select(RC4, false)?, Payload::Rc4);
        assert_eq!(Payload::select(both, true)?, Payload::Rc4);
        assert!(Payload::select(PLAINTEXT, true).is_err());
        assert!(Payload::select(0, false).is_err());
        assert!(Payload::select(4, false).is_err());

        assert_eq!(Payload::from_answer(PLAINTEXT, both)?, Payload::Plaintext);
        assert_eq!(Payload::from_answer(RC4, both)?, Payload::Rc4);
        assert!(Payload::from_answer(PLAINTEXT, RC4).is_err());
        for invalid in [0, both, 4, RC4 | 4] {
            assert!(Payload::from_answer(invalid, both).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn plaintext_preserves_encrypted_initial_payload_and_buffered_tail() -> Result<()> {
        let hash = Id20::new([2; 20]);
        let secret = [1; WIDTH];
        for initial_len in [0u16, 7, 20] {
            let (mut peer, stream) = tokio::io::duplex(128);
            let (input, _write) = halves(stream);
            let mut bytes = initial_len.to_be_bytes().to_vec();
            let greeting = b"\x13BitTorrent protocol";
            bytes.extend(greeting);
            cipher(b"keyA", &secret, hash)
                .apply_keystream(&mut bytes[..2 + usize::from(initial_len)]);
            peer.write_all(&bytes).await?;
            let mut read = Decrypt {
                input: BufReader::new(input),
                incoming: cipher(b"keyA", &secret, hash),
            };
            assert_eq!(read.read_u16().await?, initial_len);
            assert_eq!(read.input.buffer().len(), greeting.len());
            let mut reader = Payload::Plaintext.reader(read, initial_len).await?;
            peer.write_all(b"more").await?;
            peer.shutdown().await?;
            let mut received = Vec::new();
            reader.read_to_end(&mut received).await?;
            assert_eq!(received, [greeting.as_slice(), b"more"].concat());
        }
        Ok(())
    }

    #[tokio::test]
    async fn encrypted_transfer_survives_backpressure_and_partial_writes() -> Result<()> {
        let (client, server) = tokio::io::duplex(113);
        let (client_read, client_write) = halves(client);
        let (server_read, server_write) = halves(server);
        let hash = Id20::new([2; 20]);
        let payload = vec![0x71; WINDOW * 5 + 13];
        let client = async {
            let (mut read, mut write) =
                initiate(client_read, client_write, hash, true, || {}).await?;
            write.write_all(&payload).await?;
            let mut answer = vec![0; payload.len()];
            read.read_exact(&mut answer).await?;
            ensure!(answer == payload, "wrong response");
            Ok::<_, anyhow::Error>(())
        };
        let server = async {
            let (mut read, mut write, verified) =
                accept(server_read, server_write, &[Id20::new([1; 20]), hash], true).await?;
            assert_eq!(verified, hash);
            let mut received = vec![0; payload.len()];
            read.read_exact(&mut received).await?;
            ensure!(received == payload, "wrong request");
            write.write_all(&received).await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(client, server)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn only_known_torrents_can_negotiate_a_connection() {
        let (client, server) = tokio::io::duplex(1024);
        let (client_read, client_write) = halves(client);
        let (server_read, server_write) = halves(server);
        let hashes = [Id20::new([2; 20])];
        let (client, server) = tokio::join!(
            initiate(client_read, client_write, Id20::new([1; 20]), false, || {}),
            accept(server_read, server_write, &hashes, false)
        );
        assert!(client.is_err());
        assert_eq!(server.err().unwrap().to_string(), "unknown MSE torrent");
    }
}
