//! Kernel threads.
//!
//! A kernel thread is a task with its own kernel stack that never enters user mode. It
//! runs a closure in process context: it may sleep on anything (wait queues, mutexes,
//! msleep, completions) and is scheduled like any task, but the kernel is not
//! preemptible, so it keeps the CPU until it sleeps or yields. Kernel threads show up in
//! ps and /proc (with an empty cmdline, so ps shows `[name]`), ignore every signal
//! (user `kill` can't touch them), and are parented to pid 0.
//!
//! Stopping: `kthread_stop` sets the stop flag and wakes the thread; the thread notices
//! through `kthread_should_stop()` (so it must check it in its loop and in its wait
//! conditions), returns, and `kthread_stop` returns its exit code once the thread is
//! gone and its stack has been freed.
use crate::process::{self, Kind, Pid, Process, State};
use crate::sync::Completion;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

/// Shared between a kernel thread and whoever may stop it.
pub struct KthreadInfo {
    pub should_stop: AtomicBool,
    pub exit_code: AtomicI32,
    /// Completed once the thread has exited and been freed (stack included).
    pub gone: Completion,
}

/// Handle to a running kernel thread.
#[derive(Clone)]
pub struct Kthread { pub pid: Pid, pub name: String, info: Arc<KthreadInfo> }

impl Kthread {
    /// Ask the thread to stop, wake it, and wait until it has exited and been freed.
    /// Returns its exit code. Process context only; not from the thread itself.
    #[track_caller]
    pub fn stop(&self) -> i32 {
        assert!(process::current_pid() != self.pid, "kthread {} tried to stop itself", self.name);
        self.info.should_stop.store(true, Ordering::Release);
        process::wake_up_process(self.pid);
        self.info.gone.wait();
        self.info.exit_code.load(Ordering::Acquire)
    }

    pub fn has_exited(&self) -> bool { self.info.gone.is_done() }
    /// Set the stop flag without waiting (`stop` does both).
    pub fn request_stop(&self) { self.info.should_stop.store(true, Ordering::Release); }
    pub fn wake(&self) { process::wake_up_process(self.pid); }
}

type Body = Box<dyn FnOnce() -> i32 + Send>;

/// Start a kernel thread running `f`; its return value is the exit code.
pub fn spawn(name: &str, f: impl FnOnce() -> i32 + Send + 'static) -> Kthread { spawn_affine(name, None, f) }

/// Start a kernel thread that only ever runs on CPU `cpu` (per-CPU threads).
pub fn spawn_on(cpu: usize, name: &str, f: impl FnOnce() -> i32 + Send + 'static) -> Kthread { spawn_affine(name, Some(cpu), f) }

fn spawn_affine(name: &str, cpu: Option<usize>, f: impl FnOnce() -> i32 + Send + 'static) -> Kthread {
    let info = Arc::new(KthreadInfo { should_stop: AtomicBool::new(false), exit_code: AtomicI32::new(0), gone: Completion::new() });
    let body: Box<Body> = Box::new(Box::new(f));
    let arg = Box::into_raw(body) as u64;
    let pid = process::spawn_kernel(name, kthread_entry as *const () as u64, arg, info.clone(), cpu);
    Kthread { pid, name: name.to_string(), info }
}

/// `kthread_spawn(name, fn)`.
pub fn kthread_spawn(name: &str, f: impl FnOnce() -> i32 + Send + 'static) -> Kthread { spawn(name, f) }

/// `kthread_stop(thread)`: see `Kthread::stop`.
pub fn kthread_stop(t: &Kthread) -> i32 { t.stop() }

/// In a kernel thread: has `kthread_stop` been called on us?
pub fn kthread_should_stop() -> bool {
    process::with_current(|p| p.kthread.as_ref().is_some_and(|k| k.should_stop.load(Ordering::Acquire)))
}

/// The current task's kthread info (None for user processes and pid 0).
pub fn current_info() -> Option<Arc<KthreadInfo>> { process::with_current(|p| p.kthread.clone()) }

/// First code of a new kernel thread (from `switch`, with the body pointer in r12).
#[unsafe(naked)]
unsafe extern "C" fn kthread_entry() -> ! {
    core::arch::naked_asm!("mov rdi, r12", "call {main}", "ud2", main = sym kthread_main);
}

extern "C" fn kthread_main(arg: u64) -> ! {
    process::finish_task_switch();
    x86_64::instructions::interrupts::enable(); // schedule() switched to us with them off
    exit(run_body(arg))
}

/// Runs the body and returns, so every local (the boxes holding the body included) is
/// freed before `exit`, which never returns.
#[inline(never)]
fn run_body(arg: u64) -> i32 {
    let body = unsafe { Box::from_raw(arg as *mut Body) };
    (*body)()
}

/// End the current kernel thread. Its stack is freed by the next task to run.
pub fn exit(code: i32) -> ! {
    let info = current_info().expect("kthread::exit outside a kernel thread");
    info.exit_code.store(code, Ordering::Release);
    drop(info);
    process::with_current(|p| p.state = State::Dead);
    process::schedule();
    unreachable!("a dead kernel thread was scheduled");
}

/// Called once a dead kernel thread has been removed (off its stack, stack freed).
pub(crate) fn reaped(p: Box<Process>) {
    let info = p.kthread.clone();
    drop(p); // frees the kernel stack
    if let Some(i) = info { i.gone.complete_all(); }
}

/// With the scheduler up: start the kernel's own threads.
pub(crate) fn init() {
    crate::tasklet::start_ksoftirqd();
    crate::workqueue::start_workers();
}

pub fn is_kernel_thread(p: &Process) -> bool { p.kind == Kind::Kernel && p.pid != 0 }
