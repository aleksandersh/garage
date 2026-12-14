use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future;
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use garage_executor::CancelSignal;
use tokio::sync::{mpsc, watch};
use tokio::task::{self, JoinSet};
use tracing::{error, info};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadResult {
    Applied,
    Failed,
}

pub trait Worker: Send + Sync + 'static {
    type Id: Copy + Eq + Hash + Display + Send + Sync + 'static;
    type Job: Send + 'static;

    fn job_id(job: &Self::Job) -> Self::Id;

    fn next_jobs(
        &self,
        running: &HashSet<Self::Id>,
        limit: usize,
    ) -> impl Future<Output = Vec<Self::Job>>;

    fn run_job(&self, job: Self::Job, shutdown: Shutdown) -> impl Future<Output = ()> + Send;

    fn job_crashed(&self, id: Self::Id, stop: StopRequester) -> impl Future<Output = ()> + Send;

    fn reload(&self) -> ReloadResult {
        ReloadResult::Failed
    }
}

pub trait EventSource {
    fn recv(&mut self) -> impl Future<Output = Event>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Stop(Stop),
    Reload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Cancel(CancelSignal),
    Graceful,
}

#[derive(Debug, Clone, Copy)]
pub struct Pool {
    concurrency: NonZeroUsize,
    interval: Duration,
}

impl Pool {
    pub fn new(concurrency: NonZeroUsize, interval: Duration) -> Self {
        Self {
            concurrency,
            interval,
        }
    }

    pub async fn run<W: Worker>(self, worker: Arc<W>, mut events: impl EventSource) -> bool {
        let (state, _) = watch::channel(State::Running);
        let (stop_tx, mut stop_rx) = mpsc::unbounded_channel();
        let stop_requester = StopRequester(stop_tx);
        let mut jobs = RunningJobs::new(Arc::clone(&worker), stop_requester.clone());
        let mut save_failed = false;

        let stop = 'dispatch: loop {
            while jobs.len() >= self.concurrency.get() {
                tokio::select! {
                    biased;
                    event = events.recv() => match event {
                        Event::Stop(stop) => break 'dispatch stop,
                        Event::Reload => { let _ = worker.reload(); }
                    },
                    Some(()) = stop_rx.recv() => {
                        save_failed = true;
                        break 'dispatch Stop::Graceful;
                    },
                    () = jobs.join_next() => {}
                }
            }
            let free = self.concurrency.get() - jobs.len();
            let next = loop {
                tokio::select! {
                    biased;
                    event = events.recv() => match event {
                        Event::Stop(stop) => break 'dispatch stop,
                        Event::Reload => { let _ = worker.reload(); }
                    },
                    Some(()) = stop_rx.recv() => {
                        save_failed = true;
                        break 'dispatch Stop::Graceful;
                    },
                    next = worker.next_jobs(jobs.ids(), free) => break next,
                }
            };
            if next.is_empty() {
                let deadline = tokio::time::Instant::now() + self.interval;
                loop {
                    tokio::select! {
                        biased;
                        event = events.recv() => match event {
                            Event::Stop(stop) => break 'dispatch stop,
                            Event::Reload => {
                                if worker.reload() == ReloadResult::Applied {
                                    break;
                                }
                            }
                        },
                        Some(()) = stop_rx.recv() => {
                            save_failed = true;
                            break 'dispatch Stop::Graceful;
                        },
                        () = jobs.join_next() => break,
                        () = tokio::time::sleep_until(deadline) => break,
                    }
                }
            }
            for job in next.into_iter().take(free) {
                let worker = Arc::clone(&worker);
                let shutdown = Shutdown {
                    state: state.subscribe(),
                    stop: stop_requester.clone(),
                };
                jobs.spawn(W::job_id(&job), async move {
                    if !shutdown.is_stopping() {
                        worker.run_job(job, shutdown).await;
                    }
                });
            }
        };

        Self::drain(
            stop,
            &state,
            &mut jobs,
            &mut events,
            &mut stop_rx,
            &mut save_failed,
        )
        .await;
        save_failed
    }

    async fn drain<W: Worker>(
        stop: Stop,
        state: &watch::Sender<State>,
        jobs: &mut RunningJobs<W>,
        events: &mut impl EventSource,
        stop_rx: &mut mpsc::UnboundedReceiver<()>,
        save_failed: &mut bool,
    ) {
        match stop {
            Stop::Cancel(signal) => {
                state.send_replace(State::Cancelled(signal));
            }
            Stop::Graceful => {
                state.send_replace(State::Draining);
                if !jobs.is_empty() {
                    info!(
                        "Waiting for the running tasks to finish and exit: {} left",
                        jobs.len()
                    );
                }
            }
        }
        while !jobs.is_empty() {
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Event::Stop(Stop::Cancel(signal)) => {
                        state.send_replace(State::Cancelled(signal));
                    }
                    Event::Stop(Stop::Graceful) | Event::Reload => {}
                },
                Some(()) = stop_rx.recv() => {
                    *save_failed = true;
                },
                () = jobs.join_next() => {}
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Draining,
    Cancelled(CancelSignal),
}

#[derive(Clone)]
pub struct StopRequester(mpsc::UnboundedSender<()>);

impl StopRequester {
    pub fn request_stop(&self) {
        let _ = self.0.send(());
    }
}

pub struct Shutdown {
    state: watch::Receiver<State>,
    stop: StopRequester,
}

impl Shutdown {
    pub fn is_stopping(&self) -> bool {
        *self.state.borrow() != State::Running
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(*self.state.borrow(), State::Cancelled(_))
    }

    pub async fn cancelled(&mut self) -> CancelSignal {
        loop {
            if self.state.changed().await.is_err() {
                future::pending::<()>().await;
            }
            if let State::Cancelled(signal) = *self.state.borrow_and_update() {
                return signal;
            }
        }
    }

    pub fn stop_requester(&self) -> StopRequester {
        self.stop.clone()
    }
}

struct RunningJobs<W: Worker> {
    worker: Arc<W>,
    tasks: JoinSet<()>,
    ids: HashMap<task::Id, W::Id>,
    busy: HashSet<W::Id>,
    crashed: HashSet<W::Id>,
    stop_requester: StopRequester,
}

impl<W: Worker> RunningJobs<W> {
    fn new(worker: Arc<W>, stop_requester: StopRequester) -> Self {
        Self {
            worker,
            tasks: JoinSet::new(),
            ids: HashMap::new(),
            busy: HashSet::new(),
            crashed: HashSet::new(),
            stop_requester,
        }
    }

    fn len(&self) -> usize {
        self.tasks.len()
    }

    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    fn ids(&self) -> &HashSet<W::Id> {
        &self.busy
    }

    fn spawn(&mut self, id: W::Id, job: impl Future<Output = ()> + Send + 'static) {
        let handle = self.tasks.spawn(job);
        self.ids.insert(handle.id(), id);
        self.busy.insert(id);
    }

    async fn join_next(&mut self) {
        match self.tasks.join_next_with_id().await {
            Some(Ok((task_id, ()))) => {
                if let Some(id) = self.ids.remove(&task_id)
                    && !self.crashed.contains(&id)
                {
                    self.busy.remove(&id);
                }
            }
            Some(Err(err)) => {
                let Some(id) = self.ids.remove(&err.id()) else {
                    return;
                };
                error!(task_id = %id, "job {id} crashed: {err}");
                if self.crashed.insert(id) {
                    let worker = Arc::clone(&self.worker);
                    let stop = self.stop_requester.clone();
                    self.spawn(id, async move { worker.job_crashed(id, stop).await });
                }
            }
            None => future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

    use super::*;

    const CRASHING: u32 = 99;
    const STOP_REQUESTING: u32 = 98;
    const LONG: Duration = Duration::from_secs(60);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Action {
        Started(u32),
        Finished(u32),
        Cancelled(u32, CancelSignal),
        Crashed(u32),
        Reloaded,
    }

    struct FakeWorker {
        active: Arc<Mutex<Vec<u32>>>,
        released: watch::Receiver<HashSet<u32>>,
        actions: UnboundedSender<Action>,
        reload_result: ReloadResult,
        crash_requests_stop: bool,
    }

    impl FakeWorker {
        fn send(&self, action: Action) {
            self.actions.send(action).unwrap();
        }
    }

    impl Worker for FakeWorker {
        type Id = u32;
        type Job = u32;

        fn job_id(job: &u32) -> u32 {
            *job
        }

        fn next_jobs(
            &self,
            running: &HashSet<u32>,
            limit: usize,
        ) -> impl Future<Output = Vec<u32>> {
            future::ready(
                self.active
                    .lock()
                    .unwrap()
                    .iter()
                    .copied()
                    .filter(|id| !running.contains(id))
                    .take(limit)
                    .collect(),
            )
        }

        async fn run_job(&self, job: u32, mut shutdown: Shutdown) {
            self.send(Action::Started(job));
            assert_ne!(job, CRASHING, "job crashed");
            let mut released = self.released.clone();
            loop {
                tokio::select! {
                    () = async {
                        let _ = released.wait_for(|ids| ids.contains(&job)).await;
                    } => {
                        self.active.lock().expect("active lock").retain(|&id| id != job);
                        if job == STOP_REQUESTING {
                            shutdown.stop_requester().request_stop();
                        }
                        self.send(Action::Finished(job));
                        return;
                    }
                    signal = shutdown.cancelled() => {
                        self.send(Action::Cancelled(job, signal));
                        if signal == CancelSignal::Terminate {
                            return;
                        }
                    }
                }
            }
        }

        fn job_crashed(&self, id: u32, stop: StopRequester) -> impl Future<Output = ()> + Send {
            self.send(Action::Crashed(id));
            if self.crash_requests_stop {
                stop.request_stop();
            }
            std::future::ready(())
        }

        fn reload(&self) -> ReloadResult {
            self.send(Action::Reloaded);
            self.reload_result
        }
    }

    struct Events(UnboundedReceiver<Event>);

    impl EventSource for Events {
        async fn recv(&mut self) -> Event {
            match self.0.recv().await {
                Some(event) => event,
                None => future::pending().await,
            }
        }
    }

    struct Harness {
        actions: UnboundedReceiver<Action>,
        released: watch::Sender<HashSet<u32>>,
        events: UnboundedSender<Event>,
        active: Arc<Mutex<Vec<u32>>>,
    }

    impl Harness {
        async fn next_action(&mut self) -> Action {
            tokio::time::timeout(LONG, self.actions.recv())
                .await
                .expect("no action")
                .unwrap()
        }

        async fn assert_quiet(&mut self) {
            tokio::time::sleep(LONG).await;
            assert_eq!(self.actions.try_recv().ok(), None);
        }

        fn release(&self, id: u32) {
            self.released.send_modify(|ids| {
                ids.insert(id);
            });
        }

        fn add_task(&self, id: u32) {
            self.active.lock().expect("active lock").push(id);
        }

        fn stop(&self, stop: Stop) {
            self.events.send(Event::Stop(stop)).unwrap();
        }

        fn reload(&self) {
            self.events.send(Event::Reload).unwrap();
        }
    }

    async fn run_pool(
        concurrency: usize,
        active: &[u32],
        reload_result: ReloadResult,
        script: impl AsyncFnOnce(&mut Harness),
    ) -> (bool, Vec<Action>) {
        run_pool_ext(concurrency, active, reload_result, false, script).await
    }

    async fn run_pool_ext(
        concurrency: usize,
        active: &[u32],
        reload_result: ReloadResult,
        crash_requests_stop: bool,
        script: impl AsyncFnOnce(&mut Harness),
    ) -> (bool, Vec<Action>) {
        let (actions_sender, actions) = mpsc::unbounded_channel();
        let (released, released_receiver) = watch::channel(HashSet::new());
        let (events_sender, events_receiver) = mpsc::unbounded_channel();
        let active = Arc::new(Mutex::new(active.to_vec()));
        let worker = Arc::new(FakeWorker {
            active: Arc::clone(&active),
            released: released_receiver,
            actions: actions_sender,
            reload_result,
            crash_requests_stop,
        });
        let pool = Pool::new(
            NonZeroUsize::new(concurrency).unwrap(),
            Duration::from_secs(1),
        );
        let mut harness = Harness {
            actions,
            released,
            events: events_sender,
            active,
        };

        let (save_failed, ()) = tokio::join!(
            pool.run(worker, Events(events_receiver)),
            script(&mut harness)
        );

        let mut rest = Vec::new();
        while let Ok(action) = harness.actions.try_recv() {
            rest.push(action);
        }
        (save_failed, rest)
    }

    #[tokio::test(start_paused = true)]
    async fn runs_up_to_concurrency_jobs_at_once() {
        let (save_failed, rest) = run_pool(2, &[1, 2, 3], ReloadResult::Failed, async |h| {
            assert_eq!(h.next_action().await, Action::Started(1));
            assert_eq!(h.next_action().await, Action::Started(2));
            h.assert_quiet().await;

            h.release(1);
            assert_eq!(h.next_action().await, Action::Finished(1));
            assert_eq!(h.next_action().await, Action::Started(3));
            h.release(2);
            assert_eq!(h.next_action().await, Action::Finished(2));
            h.release(3);
            assert_eq!(h.next_action().await, Action::Finished(3));
            h.stop(Stop::Graceful);
        })
        .await;

        assert!(!save_failed);
        assert!(rest.is_empty(), "{rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_start_a_running_job_again() {
        let (_, rest) = run_pool(3, &[1], ReloadResult::Failed, async |h| {
            assert_eq!(h.next_action().await, Action::Started(1));
            h.assert_quiet().await;
            h.release(1);
            assert_eq!(h.next_action().await, Action::Finished(1));
            h.stop(Stop::Graceful);
        })
        .await;

        assert!(rest.is_empty(), "{rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_stop_lets_running_jobs_finish_and_starts_no_new_ones() {
        let (save_failed, rest) = run_pool(1, &[1, 2], ReloadResult::Failed, async |h| {
            assert_eq!(h.next_action().await, Action::Started(1));
            h.stop(Stop::Graceful);
            h.assert_quiet().await;
            h.release(1);
        })
        .await;

        assert!(!save_failed);
        assert_eq!(rest, [Action::Finished(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_signals_every_running_job() {
        let (_, rest) = run_pool(2, &[1, 2, 3], ReloadResult::Failed, async |h| {
            assert_eq!(h.next_action().await, Action::Started(1));
            assert_eq!(h.next_action().await, Action::Started(2));
            h.stop(Stop::Cancel(CancelSignal::Terminate));
        })
        .await;

        assert_eq!(rest.len(), 2, "{rest:?}");
        assert!(rest.contains(&Action::Cancelled(1, CancelSignal::Terminate)));
        assert!(rest.contains(&Action::Cancelled(2, CancelSignal::Terminate)));
    }

    #[tokio::test(start_paused = true)]
    async fn signals_after_stop_reach_running_jobs() {
        let (_, rest) = run_pool(1, &[1], ReloadResult::Failed, async |h| {
            assert_eq!(h.next_action().await, Action::Started(1));
            h.stop(Stop::Graceful);
            h.assert_quiet().await;
            h.stop(Stop::Cancel(CancelSignal::Interrupt));
            assert_eq!(
                h.next_action().await,
                Action::Cancelled(1, CancelSignal::Interrupt)
            );
            h.stop(Stop::Cancel(CancelSignal::Terminate));
        })
        .await;

        assert_eq!(rest, [Action::Cancelled(1, CancelSignal::Terminate)]);
    }

    #[tokio::test(start_paused = true)]
    async fn crashed_job_is_reported_once_and_not_run_again() {
        let (_, rest) = run_pool(2, &[CRASHING], ReloadResult::Failed, async |h| {
            assert_eq!(h.next_action().await, Action::Started(CRASHING));
            assert_eq!(h.next_action().await, Action::Crashed(CRASHING));
            h.assert_quiet().await;
            h.stop(Stop::Graceful);
        })
        .await;

        assert!(rest.is_empty(), "{rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn successful_reload_while_idle_wakes_pool() {
        let (_, rest) = run_pool(2, &[], ReloadResult::Applied, async |h| {
            h.assert_quiet().await;
            h.add_task(1);
            h.reload();
            assert_eq!(h.next_action().await, Action::Reloaded);
            assert_eq!(h.next_action().await, Action::Started(1));
            h.release(1);
            assert_eq!(h.next_action().await, Action::Finished(1));
            h.stop(Stop::Graceful);
        })
        .await;

        assert!(rest.is_empty(), "{rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_reload_while_idle_keeps_waiting() {
        let (_, rest) = run_pool(2, &[], ReloadResult::Failed, async |h| {
            h.assert_quiet().await;
            h.add_task(1);
            h.reload();
            assert_eq!(h.next_action().await, Action::Reloaded);
            h.stop(Stop::Graceful);
        })
        .await;

        assert!(rest.is_empty(), "{rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn stop_request_from_job_drains_and_returns_true() {
        let (save_failed, rest) = run_pool(
            2,
            &[1, STOP_REQUESTING, 3],
            ReloadResult::Failed,
            async |h| {
                assert_eq!(h.next_action().await, Action::Started(1));
                assert_eq!(h.next_action().await, Action::Started(STOP_REQUESTING));
                h.release(STOP_REQUESTING);
                assert_eq!(h.next_action().await, Action::Finished(STOP_REQUESTING));
                h.assert_quiet().await;
                h.release(1);
            },
        )
        .await;

        assert!(save_failed);
        assert_eq!(rest, [Action::Finished(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_request_from_crash_handler_drains_and_returns_true() {
        let (save_failed, rest) =
            run_pool_ext(2, &[1, CRASHING], ReloadResult::Failed, true, async |h| {
                assert_eq!(h.next_action().await, Action::Started(1));
                assert_eq!(h.next_action().await, Action::Started(CRASHING));
                assert_eq!(h.next_action().await, Action::Crashed(CRASHING));
                h.assert_quiet().await;
                h.release(1);
            })
            .await;

        assert!(save_failed);
        assert_eq!(rest, [Action::Finished(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_request_starts_no_queued_job() {
        let (save_failed, rest) =
            run_pool(1, &[STOP_REQUESTING, 2], ReloadResult::Failed, async |h| {
                assert_eq!(h.next_action().await, Action::Started(STOP_REQUESTING));
                h.release(STOP_REQUESTING);
                assert_eq!(h.next_action().await, Action::Finished(STOP_REQUESTING));
                h.assert_quiet().await;
            })
            .await;

        assert!(save_failed);
        assert!(rest.is_empty(), "{rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn reload_while_running_does_not_interrupt() {
        let (_, rest) = run_pool(1, &[1], ReloadResult::Applied, async |h| {
            assert_eq!(h.next_action().await, Action::Started(1));
            h.reload();
            assert_eq!(h.next_action().await, Action::Reloaded);
            h.assert_quiet().await;
            h.release(1);
            assert_eq!(h.next_action().await, Action::Finished(1));
            h.stop(Stop::Graceful);
        })
        .await;

        assert!(rest.is_empty(), "{rest:?}");
    }
}
