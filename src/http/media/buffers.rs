//! Recycle a few read buffers within one HTTP response. Hyper may queue
//! multiple frames or split a frame, so only the last owner can return it.
use std::{io, sync::Arc};

use bytes::Bytes;
use parking_lot::Mutex;

use super::{BUFFER, Reader};

// Reuse up to 512 KiB per response, only as needed for queued HTTP writes.
const MAX_SPARE: usize = 8;

#[derive(Default)]
pub(super) struct Pool {
    spare: Mutex<Vec<Box<[u8]>>>,
}

impl Pool {
    fn take(self: &Arc<Self>) -> Block {
        let spare = self.spare.lock().pop();
        Block {
            bytes: spare.unwrap_or_else(|| vec![0; BUFFER].into_boxed_slice()),
            used: 0,
            pool: self.clone(),
        }
    }

    pub(super) async fn read(self: &Arc<Self>, reader: &mut Reader) -> io::Result<Option<Bytes>> {
        let mut block = self.take();
        block.used = reader.read(&mut block.bytes).await?;
        Ok((block.used != 0).then(|| Bytes::from_owner(block)))
    }
}

struct Block {
    bytes: Box<[u8]>,
    used: usize,
    pool: Arc<Pool>,
}

impl AsRef<[u8]> for Block {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[..self.used]
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        let mut spare = self.pool.spare.lock();
        if spare.len() < MAX_SPARE {
            spare.push(std::mem::take(&mut self.bytes));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slice_keeps_its_block_and_short_reads_never_expose_the_tail() {
        let pool = Arc::new(Pool::default());
        let mut block = pool.take();
        block.bytes[..4].copy_from_slice(b"abcd");
        block.used = 4;
        let frame = Bytes::from_owner(block);
        let kept = frame.slice(1..3);
        drop(frame);
        assert!(pool.spare.lock().is_empty());
        assert_eq!(kept, &b"bc"[..]);
        drop(kept);
        assert_eq!(pool.spare.lock().len(), 1);

        let mut next = pool.take();
        assert_eq!(next.used, 0);
        next.bytes[0] = b'x';
        next.used = 1;
        assert_eq!(Bytes::from_owner(next), &b"x"[..]);
    }

    #[test]
    fn a_slow_receiver_cannot_enlarge_the_spare_pool() {
        let pool = Arc::new(Pool::default());
        let blocks: Vec<_> = (0..MAX_SPARE + 5).map(|_| pool.take()).collect();
        drop(blocks);
        assert_eq!(pool.spare.lock().len(), MAX_SPARE);
    }
}
