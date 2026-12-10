//! Reusable, exclusive worker leases for bounded synchronous searches.
//! No request borrows cross a thread boundary: jobs own their input.
//! A dropped task waits for completion before its scan permit can unwind.
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send + 'static>;
const MAX_IDLE: usize = 8;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

struct Worker {
    send: mpsc::SyncSender<Job>,
    thread: std::thread::JoinHandle<()>,
}
impl Worker {
    fn start() -> std::io::Result<Self> {
        Self::with_timeout(IDLE_TIMEOUT)
    }
    fn with_timeout(timeout:Duration)->std::io::Result<Self>{
        let (send, recv) = mpsc::sync_channel::<Job>(0);
        let thread=std::thread::Builder::new()
            .name("codex-search".into())
            .spawn(move || {
                while let Ok(job) = recv.recv_timeout(timeout) {
                    // A failed request must not kill a reusable worker.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })?;
        Ok(Self { send,thread })
    }
}

#[derive(Default)]
pub(super) struct Pool {
    idle: Mutex<Vec<Worker>>,
}
static POOL: OnceLock<Pool> = OnceLock::new();

impl Pool {
    pub(super) fn global() -> &'static Self {
        POOL.get_or_init(Self::default)
    }
    pub(super) fn lease(&self) -> Lease<'_> {
        Lease {
            pool: self,
            workers: Vec::new(),
        }
    }
}

pub(super) struct Lease<'a> {
    pool: &'a Pool,
    workers: Vec<Worker>,
}
impl Lease<'_> {
    pub(super) fn ensure(&mut self, count: usize) -> std::io::Result<()> {
        // Expired workers may also belong to a long-lived lease. Preserve
        // indices and restart before admitting another batch.
        for worker in self.workers.iter_mut().take(count){
            if worker.thread.is_finished(){*worker=Worker::start()?;}
        }
        while self.workers.len() < count {
            let cached = {
                let mut idle=self.pool.idle.lock().unwrap_or_else(|e|e.into_inner());
                idle.retain(|w|!w.thread.is_finished());
                idle.pop()
            };
            self.workers.push(match cached {
                Some(worker) => worker,
                None => Worker::start()?,
            });
        }
        Ok(())
    }
    pub(super) fn submit<R: Send + 'static>(
        &self,
        index: usize,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Task<'_, R> {
        let (send, recv) = mpsc::sync_channel(1);
        let job: Job = Box::new(move || {
            let result = f();
            let _ = send.send(result);
        });
        // If a worker unexpectedly exits, execute its unconsumed job on the
        // caller rather than losing results. The caller owns a scan permit.
        if let Err(error) = self.workers[index].send.send(job) {
            (error.0)();
        }
        Task {
            recv: Some(recv),
            lease: std::marker::PhantomData,
        }
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut idle = self.pool.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain(|w|!w.thread.is_finished());
        self.workers.retain(|w|!w.thread.is_finished());
        let room = MAX_IDLE.saturating_sub(idle.len());
        idle.extend(self.workers.drain(..room.min(self.workers.len())));
        // Remaining senders close their idle worker threads.
    }
}

pub(super) struct Task<'lease, R> {
    recv: Option<mpsc::Receiver<R>>,
    lease: std::marker::PhantomData<&'lease ()>,
}
impl<R> Task<'_, R> {
    pub(super) fn wait(mut self) -> R {
        self.recv
            .take()
            .unwrap()
            .recv()
            .expect("search worker panicked")
    }
}
impl<R> Drop for Task<'_, R> {
    fn drop(&mut self) {
        if let Some(recv) = self.recv.take() {
            let _ = recv.recv();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_worker_restarts_without_losing_jobs(){
        let pool=Pool::default();
        let worker=Worker::with_timeout(Duration::from_millis(5)).unwrap();
        let deadline=std::time::Instant::now()+Duration::from_secs(2);
        while !worker.thread.is_finished(){
            assert!(std::time::Instant::now()<deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut lease=pool.lease();
        lease.workers.push(worker);
        lease.ensure(1).unwrap();
        assert_eq!(lease.submit(0,||42).wait(),42);
        assert!(!lease.workers[0].thread.is_finished());
    }
    #[test]
    fn workers_survive_requests_and_leases_remain_exclusive() {
        let pool = Pool::default();
        let ids = |lease: &Lease<'_>| {
            (0..2)
                .map(|i| lease.submit(i, || std::thread::current().id()))
                .collect::<Vec<_>>()
                .into_iter()
                .map(Task::wait)
                .collect::<std::collections::HashSet<_>>()
        };
        let mut first = pool.lease();
        first.ensure(2).unwrap();
        let initial = ids(&first);
        let mut concurrent = pool.lease();
        concurrent.ensure(2).unwrap();
        assert!(initial.is_disjoint(&ids(&concurrent)));
        drop(first);
        let mut next = pool.lease();
        next.ensure(2).unwrap();
        assert_eq!(initial, ids(&next));
    }
    #[test]
    fn dropping_uncollected_result_waits_and_panics_do_not_kill_worker() {
        let pool = Pool::default();
        let mut lease = pool.lease();
        lease.ensure(1).unwrap();
        let complete = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = complete.clone();
        drop(lease.submit(0, move || {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }));
        assert!(complete.load(std::sync::atomic::Ordering::Acquire));
        let task = lease.submit(0, || panic!("intentional test panic"));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.wait())).is_err());
        assert_eq!(lease.submit(0, || 42).wait(), 42);
    }
}
