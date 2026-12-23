//! A reader-writer lock for data that is read far more often than it is
//! written: the storage as a whole, which every statement takes in shared
//! mode and only DDL, checkpoints and replica reloads (and replicated DDL)
//! take exclusively.
//!
//! `std::sync::RwLock` keeps one reader count, so every reader on every
//! core writes the same cache line: with many sessions reading at once,
//! taking and releasing the lock costs more than a short query. Here each
//! thread counts itself in one of several padded slots instead, and a
//! writer raises a flag and waits until every slot is empty (the same idea
//! as Linux's percpu-rwsem). Readers that find the flag raised wait on a
//! condition variable until the writer is done. Writers are preferred: once
//! one waits, new readers wait behind it.

use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

const SLOTS: usize = 16;

#[repr(align(128))]
struct Slot(AtomicUsize);

pub struct RmLock<T> {
    readers: [Slot; SLOTS],
    writer: AtomicBool,
    /// Serializes writers.
    write_mutex: Mutex<()>,
    /// Readers waiting for a writer to finish.
    waiters: AtomicUsize,
    wait_mutex: Mutex<()>,
    wake: Condvar,
    /// Times a writer has taken the lock. Readers see a value that cannot
    /// change while they hold the lock, so it tells whether anything that
    /// only changes under exclusive access (the catalog) may have changed
    /// since they last looked.
    epoch: AtomicU64,
    data: UnsafeCell<T>,
}

// SAFETY: like RwLock: shared references only while readers are counted
// and no writer holds the lock; the writer has exclusive access.
unsafe impl<T: Send> Send for RmLock<T> {}
unsafe impl<T: Send + Sync> Sync for RmLock<T> {}

thread_local! {
    static MY_SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
}
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);

fn my_slot() -> usize {
    MY_SLOT.with(|s| {
        if s.get() == usize::MAX {
            s.set(NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % SLOTS);
        }
        s.get()
    })
}

fn lock_ignoring_poison<G>(m: &Mutex<G>) -> MutexGuard<'_, G> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl<T> RmLock<T> {
    pub fn new(data: T) -> Self {
        RmLock {
            readers: std::array::from_fn(|_| Slot(AtomicUsize::new(0))),
            writer: AtomicBool::new(false),
            write_mutex: Mutex::new(()),
            waiters: AtomicUsize::new(0),
            wait_mutex: Mutex::new(()),
            wake: Condvar::new(),
            epoch: AtomicU64::new(0),
            data: UnsafeCell::new(data),
        }
    }

    pub fn read(&self) -> RmReadGuard<'_, T> {
        let slot = my_slot();
        loop {
            // SeqCst on both sides: either we see the writer's flag, or
            // the writer sees our count (and waits for it).
            self.readers[slot].0.fetch_add(1, Ordering::SeqCst);
            if !self.writer.load(Ordering::SeqCst) {
                return RmReadGuard { lock: self, slot };
            }
            self.readers[slot].0.fetch_sub(1, Ordering::SeqCst);
            let mut g = lock_ignoring_poison(&self.wait_mutex);
            self.waiters.fetch_add(1, Ordering::SeqCst);
            while self.writer.load(Ordering::SeqCst) {
                g = self.wake.wait(g).unwrap_or_else(|p| p.into_inner());
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub fn write(&self) -> RmWriteGuard<'_, T> {
        let serial = lock_ignoring_poison(&self.write_mutex);
        self.writer.store(true, Ordering::SeqCst);
        let mut spins = 0u32;
        while self.readers.iter().any(|s| s.0.load(Ordering::SeqCst) != 0) {
            spins += 1;
            if spins < 100 {
                std::hint::spin_loop();
            } else if spins < 200 {
                std::thread::yield_now();
            } else {
                // a long scan holds the lock: poll gently
                std::thread::sleep(Duration::from_micros(20));
            }
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
        RmWriteGuard { lock: self, _serial: serial }
    }

    /// Whether anyone holds the lock (for debug checks).
    pub fn is_locked(&self) -> bool {
        self.writer.load(Ordering::SeqCst) || self.readers.iter().any(|s| s.0.load(Ordering::SeqCst) != 0)
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }

    fn release_write(&self) {
        self.writer.store(false, Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) > 0 {
            let _g = lock_ignoring_poison(&self.wait_mutex);
            self.wake.notify_all();
        }
    }
}

impl<T: Default> Default for RmLock<T> {
    fn default() -> Self {
        RmLock::new(T::default())
    }
}

pub struct RmReadGuard<'a, T> {
    lock: &'a RmLock<T>,
    slot: usize,
}

impl<T> Deref for RmReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: we are counted as a reader and no writer holds the lock
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> RmLock<T> {
    /// Writer epoch without taking the lock (a hint: a writer may be
    /// running; under a read guard use `RmReadGuard::write_epoch`).
    pub fn epoch_hint(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }
}

impl<T> RmReadGuard<'_, T> {
    /// Writer epoch: equal values seen under two read guards mean no
    /// writer held the lock in between.
    pub fn write_epoch(&self) -> u64 {
        self.lock.epoch.load(Ordering::SeqCst)
    }
}

impl<T> Drop for RmReadGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.readers[self.slot].0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct RmWriteGuard<'a, T> {
    lock: &'a RmLock<T>,
    _serial: MutexGuard<'a, ()>,
}

impl<T> Deref for RmWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: exclusive access
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for RmWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: exclusive access
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for RmWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.release_write();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn readers_share_writers_exclude() {
        let l = Arc::new(RmLock::new(0u64));
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let l = l.clone();
                std::thread::spawn(move || {
                    for k in 0..20_000u64 {
                        if (k + i) % 10 == 0 {
                            let mut w = l.write();
                            // nobody else may see the odd intermediate value
                            *w += 1;
                            assert_eq!(*w % 2, 1);
                            *w += 1;
                        } else {
                            let r = l.read();
                            assert_eq!(*r % 2, 0);
                        }
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(*l.read(), 8 * 2_000 * 2);
    }

    #[test]
    fn writer_waits_for_reader() {
        let l = Arc::new(RmLock::new(()));
        let r = l.read();
        assert!(l.is_locked());
        let l2 = l.clone();
        let t = std::time::Instant::now();
        let h = std::thread::spawn(move || {
            let _w = l2.write();
            t.elapsed()
        });
        std::thread::sleep(Duration::from_millis(50));
        drop(r);
        assert!(h.join().unwrap() >= Duration::from_millis(40));
        assert!(!l.is_locked());
    }
}
