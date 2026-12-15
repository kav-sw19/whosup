//! The live view never waits for discovery. One worker owns the scanner and
//! its incremental caches. At most one request is outstanding; the UI keeps
//! only a dirty bit for further refreshes, not a backlog of scans.

use crate::Snapshot;
use std::{io, sync::mpsc};

pub struct Worker {
    requests: mpsc::Sender<i64>,
    results: mpsc::Receiver<Snapshot>,
    window: Option<i64>,
}

impl Worker {
    pub fn spawn(mut scan: impl FnMut(i64) -> Snapshot + Send + 'static) -> Self {
        let (requests, rx) = mpsc::channel();
        let (tx, results) = mpsc::channel();
        std::thread::spawn(move || {
            for window in rx {
                if tx.send(scan(window)).is_err() {
                    break;
                }
            }
        });
        Self { requests, results, window: None }
    }

    pub fn idle(&self) -> bool {
        self.window.is_none()
    }

    pub fn request(&mut self, window: i64) -> io::Result<()> {
        debug_assert!(self.idle());
        self.requests.send(window).map_err(|_| io::Error::other("scanner stopped"))?;
        self.window = Some(window);
        Ok(())
    }

    pub fn poll(&mut self, current_window: i64) -> io::Result<Option<Snapshot>> {
        match self.results.try_recv() {
            Ok(snapshot) => {
                // The user can change history while a slow scan is running.
                // Discard stale results; the UI will request the latest range.
                Ok((self.window.take() == Some(current_window)).then_some(snapshot))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(io::Error::other("scanner stopped")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn slow_scans_do_not_block_polling_or_replace_a_new_range() {
        let (release, gate) = mpsc::channel();
        let mut worker = Worker::spawn(move |window| {
            if window == 30 {
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            crate::demo::snapshot()
        });
        worker.request(30).unwrap();
        assert!(worker.poll(30).unwrap().is_none());
        assert!(!worker.idle());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !worker.idle() {
            assert!(worker.poll(7).unwrap().is_none());
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        worker.request(7).unwrap();
        while worker.poll(7).unwrap().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(worker.idle());
    }
}
