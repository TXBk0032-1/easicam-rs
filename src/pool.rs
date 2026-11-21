//! Fixed-capacity pool of frame buffers (design doc §5 "防泄漏").
//!
//! Buffers are allocated once and recycled. The pool never grows past `capacity`,
//! so a stalled renderer cannot make the resident process use unbounded memory:
//! when the pool is empty, [`FramePool::acquire`] returns `None` and the caller drops
//! the incoming frame.

#[derive(Debug)]
pub struct FramePool {
    free: Vec<Vec<u8>>,
    buf_size: usize,
    capacity: usize,
    /// Buffers currently handed out (`acquire` minus `release`).
    in_use: usize,
}

impl FramePool {
    /// Create a pool of `capacity` buffers of `buf_size` bytes each.
    /// Buffers are allocated up front so no allocation happens on the frame path.
    pub fn new(capacity: usize, buf_size: usize) -> Self {
        let free = (0..capacity).map(|_| vec![0u8; buf_size]).collect();
        Self {
            free,
            buf_size,
            capacity,
            in_use: 0,
        }
    }

    /// Take a buffer, or `None` if all `capacity` buffers are in use.
    pub fn acquire(&mut self) -> Option<Vec<u8>> {
        let buf = self.free.pop()?;
        self.in_use += 1;
        Some(buf)
    }

    /// Return a buffer to the pool. A buffer of the wrong size, or one returned while
    /// nothing is handed out, did not come from this pool: it is dropped and does not
    /// count against `in_use`.
    pub fn release(&mut self, buf: Vec<u8>) {
        if buf.len() != self.buf_size || self.in_use == 0 {
            return;
        }
        self.in_use -= 1;
        self.free.push(buf);
    }

    pub fn in_use(&self) -> usize {
        self.in_use
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_hands_out_more_than_capacity() {
        let mut pool = FramePool::new(2, 16);
        let a = pool.acquire().unwrap();
        let b = pool.acquire().unwrap();
        assert!(pool.acquire().is_none());
        assert_eq!(pool.in_use(), 2);
        pool.release(a);
        assert!(pool.acquire().is_some());
        drop(b);
    }

    #[test]
    fn buffers_are_recycled_with_same_size() {
        let mut pool = FramePool::new(1, 32);
        let buf = pool.acquire().unwrap();
        assert_eq!(buf.len(), 32);
        pool.release(buf);
        assert_eq!(pool.in_use(), 0);
        assert_eq!(pool.acquire().unwrap().len(), 32);
    }

    #[test]
    fn foreign_buffer_is_not_added_back() {
        let mut pool = FramePool::new(1, 8);
        let _held = pool.acquire().unwrap();
        pool.release(vec![0u8; 3]); // wrong size: dropped
        assert_eq!(pool.in_use(), 1, "the held buffer is still out");
        assert!(
            pool.acquire().is_none(),
            "pool must not exceed its capacity"
        );
    }

    #[test]
    fn release_without_acquire_does_not_underflow() {
        let mut pool = FramePool::new(1, 4);
        pool.release(vec![0u8; 4]);
        assert_eq!(pool.in_use(), 0);
        assert!(pool.free.len() + pool.in_use() <= pool.capacity());
    }
}
