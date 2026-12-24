//! Loopback peer with explicit control over block delivery and corruption.
use anyhow::Result;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::common::data;

pub(super) const PIECE: usize = 64 * 1024;
pub(super) const BLOCK: usize = 16 * 1024;

pub(super) async fn connect(listener: &TcpListener, id: u8, pieces: u8) -> Result<TcpStream> {
    connect_with_window(listener, id, pieces, None).await
}

pub(super) async fn connect_with_window(
    listener: &TcpListener,
    id: u8,
    pieces: u8,
    window: Option<usize>,
) -> Result<TcpStream> {
    let (mut stream, _) = listener.accept().await?;
    let mut handshake = [0; 68];
    stream.read_exact(&mut handshake).await?;
    assert_eq!(&handshake[1..20], b"BitTorrent protocol");
    handshake[20..28].fill(0);
    if window.is_some() {
        handshake[25] = 0x10;
    }
    handshake[48..].fill(id);
    stream.write_all(&handshake).await?;
    if let Some(window) = window {
        let hello = format!("d4:reqqi{window}ee");
        stream.write_u32((hello.len() + 2) as u32).await?;
        stream.write_all(&[20, 0]).await?;
        stream.write_all(hello.as_bytes()).await?;
    }
    // Bitfield followed by Unchoke.
    stream
        .write_all(&[0, 0, 0, 2, 5, pieces, 0, 0, 0, 1, 1])
        .await?;
    Ok(stream)
}

pub(super) async fn block_message(stream: &mut TcpStream, kind: u8) -> Result<(usize, usize)> {
    loop {
        let length = stream.read_u32().await? as usize;
        assert!(length <= 4096);
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        if bytes.first() != Some(&kind) {
            continue;
        }
        assert_eq!(length, 13);
        let index = u32::from_be_bytes(bytes[1..5].try_into()?) as usize;
        let offset = u32::from_be_bytes(bytes[5..9].try_into()?) as usize;
        assert_eq!(u32::from_be_bytes(bytes[9..].try_into()?) as usize, BLOCK);
        return Ok((index, offset));
    }
}

pub(super) fn piece_message(index: usize, offset: usize) -> Vec<u8> {
    piece_message_with_length(index, offset, PIECE)
}

pub(super) fn piece_message_with_length(
    index: usize,
    offset: usize,
    piece_length: usize,
) -> Vec<u8> {
    let mut message = Vec::with_capacity(BLOCK + 13);
    message.extend_from_slice(&((BLOCK + 9) as u32).to_be_bytes());
    message.push(7);
    message.extend_from_slice(&(index as u32).to_be_bytes());
    message.extend_from_slice(&(offset as u32).to_be_bytes());
    message.extend_from_slice(&data(index * piece_length + offset, BLOCK));
    message
}

pub(super) async fn send_block(stream: &mut TcpStream, index: usize, offset: usize) -> Result<()> {
    stream.write_all(&piece_message(index, offset)).await?;
    Ok(())
}
