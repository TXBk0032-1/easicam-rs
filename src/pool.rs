//! 直播帧缓冲按需分配，由当前采集周期独占回收通道。

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

pub struct FramePool {
    returned: Receiver<Vec<u8>>,
    recycler: Sender<Vec<u8>>,
    buf_size: usize,
    unallocated: usize,
    #[cfg(windows)]
    capacity: usize,
}

impl FramePool {
    pub fn new(capacity: usize, buf_size: usize) -> Self {
        let (recycler, returned) = channel();
        Self {
            returned,
            recycler,
            buf_size,
            unallocated: capacity,
            #[cfg(windows)]
            capacity,
        }
    }

    pub fn acquire(&mut self) -> Option<Vec<u8>> {
        if let Ok(buf) = self.returned.try_recv() {
            return Some(buf);
        }
        self.unallocated = self.unallocated.checked_sub(1)?;
        Some(vec![0; self.buf_size])
    }

    pub fn wait_for_buffer(&self, timeout: Duration) -> Option<Vec<u8>> {
        self.returned.recv_timeout(timeout).ok()
    }

    pub fn recycler(&self) -> Sender<Vec<u8>> {
        self.recycler.clone()
    }

    #[cfg(windows)]
    pub(crate) fn allocated(&self) -> usize {
        self.capacity - self.unallocated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_allocated_on_demand_and_reused_up_to_capacity() {
        let mut pool = FramePool::new(2, 32);
        assert_eq!(pool.unallocated, 2);
        let a = pool.acquire().unwrap();
        let b = pool.acquire().unwrap();
        assert!(pool.acquire().is_none());
        let address = a.as_ptr();
        pool.recycler().send(a).unwrap();
        let reused = pool.acquire().unwrap();
        assert_eq!(reused.as_ptr(), address);
        assert_eq!(b.len(), 32);
    }

    #[test]
    fn a_late_buffer_cannot_return_to_a_new_pool_of_the_same_size() {
        let mut old = FramePool::new(1, 32);
        let buf = old.acquire().unwrap();
        let recycler = old.recycler();
        drop(old);

        let mut new = FramePool::new(1, 32);
        let _held = new.acquire().unwrap();
        assert!(recycler.send(buf).is_err());
        assert!(new.acquire().is_none());
    }
}
