//! Waker-based executor: only tasks that were woken get polled.
use super::{Task, TaskId};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::task::Wake;
use alloc::vec::Vec;
use core::task::{Context, Poll, Waker};
use crossbeam_queue::ArrayQueue;
use crate::sync::SpinLock;

const MAX_TASKS: usize = 128;

/// Set when a task is woken; tells the process scheduler that pid 0 has async work.
pub static EXECUTOR_HAS_WORK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Tasks spawned from *inside* running tasks land here, then get picked up by the executor.
static SPAWN_QUEUE: SpinLock<SpawnQueue> = SpinLock::new(SpawnQueue(Vec::new()));

/// Tasks aren't `Send` (they may hold `Rc`), so a `Vec<Task>` can't live in a static.
/// That's sound here: the kernel is single-core, and this queue is only touched from
/// task context (never from interrupt handlers), so tasks never cross threads.
struct SpawnQueue(Vec<Task>);
unsafe impl Send for SpawnQueue {}

/// Spawn a task from inside another task. Don't call it from an interrupt handler.
pub fn spawn(task: Task) {
    x86_64::instructions::interrupts::without_interrupts(|| SPAWN_QUEUE.lock().0.push(task));
    EXECUTOR_HAS_WORK.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Snapshot of (id, name) for every live task, for the `ps` shell command.
pub static TASK_LIST: SpinLock<Vec<(u64, &'static str)>> = SpinLock::new(Vec::new());

pub struct Executor {
    tasks: BTreeMap<TaskId, Task>,
    ready: Arc<ArrayQueue<TaskId>>, // shared with wakers, which may fire from interrupts
    waker_cache: BTreeMap<TaskId, Waker>,
}

impl Default for Executor {
    fn default() -> Self { Self::new() }
}

impl Executor {
    pub fn new() -> Self {
        Executor {
            tasks: BTreeMap::new(),
            ready: Arc::new(ArrayQueue::new(MAX_TASKS)),
            waker_cache: BTreeMap::new(),
        }
    }

    pub fn spawn(&mut self, task: Task) {
        let id = task.id;
        if self.tasks.insert(id, task).is_some() {
            panic!("task with same ID already exists");
        }
        self.ready.push(id).expect("ready queue full");
    }

    /// Number of tasks that haven't finished yet.
    pub fn task_count(&self) -> usize { self.tasks.len() }

    fn adopt_spawned(&mut self) {
        let new: Vec<Task> =
            x86_64::instructions::interrupts::without_interrupts(|| core::mem::take(&mut SPAWN_QUEUE.lock().0));
        for t in new { self.spawn(t); }
    }

    /// Poll every task that has been woken. Returns when the ready queue is empty.
    pub fn run_ready_tasks(&mut self) {
        self.adopt_spawned();
        let Self { tasks, ready, waker_cache } = self;
        while let Some(id) = ready.pop() {
            let Some(task) = tasks.get_mut(&id) else { continue }; // already finished
            let waker = waker_cache
                .entry(id)
                .or_insert_with(|| TaskWaker::new(id, ready.clone()));
            let mut cx = Context::from_waker(waker);
            if let Poll::Ready(()) = task.poll(&mut cx) {
                tasks.remove(&id);
                waker_cache.remove(&id);
            }
        }
        let list = self.tasks.values().map(|t| (t.id.0, t.name)).collect();
        *TASK_LIST.lock() = list;
    }

    /// Run until every task has finished (used by tests).
    pub fn run_until_done(&mut self) {
        loop {
            self.run_ready_tasks();
            self.adopt_spawned();
            if self.tasks.is_empty() { return; }
            self.sleep_if_idle();
        }
    }

    /// Run forever.
    pub fn run(&mut self) -> ! {
        loop {
            self.run_ready_tasks();
            self.sleep_if_idle();
        }
    }

    fn sleep_if_idle(&self) {
        use x86_64::instructions::interrupts;
        // Disable interrupts before checking, so a wake-up can't slip in between the
        // check and the `hlt` (which would leave us asleep with work queued).
        interrupts::disable();
        if self.ready.is_empty() && SPAWN_QUEUE.lock().0.is_empty() {
            EXECUTOR_HAS_WORK.store(false, core::sync::atomic::Ordering::Relaxed);
            if crate::process::others_runnable() {
                crate::process::schedule(); // let user processes run; we're back when a task wakes
                interrupts::enable();
            } else {
                interrupts::enable_and_hlt(); // atomic: `sti; hlt`
            }
        } else {
            interrupts::enable();
        }
    }
}

struct TaskWaker { id: TaskId, ready: Arc<ArrayQueue<TaskId>> }

impl TaskWaker {
    fn new(id: TaskId, ready: Arc<ArrayQueue<TaskId>>) -> Waker {
        Waker::from(Arc::new(TaskWaker { id, ready }))
    }
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) { self.wake_by_ref(); }
    fn wake_by_ref(self: &Arc<Self>) {
        // A task woken twice before it runs is queued twice; the second poll is harmless.
        let _ = self.ready.push(self.id);
        EXECUTOR_HAS_WORK.store(true, core::sync::atomic::Ordering::Relaxed);
    }
}
