use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

pub(crate) type Task = Box<dyn FnOnce() + Send>;

const SPIN_ITERS: u32 = 1_500;

#[derive(Default)]
struct Queue {
    tasks: Vec<Task>,
    parked_workers: usize,
    panic: Option<Box<dyn Any + Send>>,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    done: Condvar,
    generation: AtomicU64,
    remaining: AtomicUsize,
    closing: AtomicBool,
    caller_parked: AtomicBool,
}

#[derive(Default)]
pub(crate) struct WorkerPool {
    capacity: OnceLock<usize>,
    shared: Option<Arc<Shared>>,
    workers: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    pub(crate) fn capacity(&self) -> usize {
        *self
            .capacity
            .get_or_init(|| thread::available_parallelism().map_or(1, |n| n.get()))
    }

    pub(crate) fn execute(&mut self, mut tasks: Vec<Task>) {
        let caller_task = tasks.pop().expect("nonempty batch");
        let workers = tasks.len().min(self.capacity() - 1);
        if workers == 0 {
            caller_task();
            for task in tasks {
                task();
            }
            return;
        }
        let shared = self.shared.get_or_insert_with(Arc::default);
        while self.workers.len() < workers {
            let shared = Arc::clone(shared);
            self.workers.push(thread::spawn(move || worker(&shared)));
        }
        {
            let mut queue = shared.queue.lock().unwrap();
            shared.remaining.store(tasks.len(), Ordering::Release);
            shared.caller_parked.store(false, Ordering::Release);
            queue.tasks = tasks;
            shared.generation.fetch_add(1, Ordering::Release);
            if queue.parked_workers > 0 {
                shared.ready.notify_all();
            }
        }
        let panic = catch_unwind(AssertUnwindSafe(caller_task)).err();
        for _ in 0..SPIN_ITERS {
            if shared.remaining.load(Ordering::Acquire) == 0 {
                break;
            }
            std::hint::spin_loop();
        }
        if shared.remaining.load(Ordering::Acquire) != 0 {
            let mut queue = shared.queue.lock().unwrap();
            shared.caller_parked.store(true, Ordering::SeqCst);
            while shared.remaining.load(Ordering::SeqCst) != 0 {
                queue = shared.done.wait(queue).unwrap();
            }
            shared.caller_parked.store(false, Ordering::Relaxed);
        }
        let mut queue = shared.queue.lock().unwrap();
        let panic = panic.or_else(|| queue.panic.take());
        drop(queue);
        if let Some(payload) = panic {
            resume_unwind(payload);
        }
    }
}

fn worker(shared: &Shared) {
    loop {
        let (task, seen_gen) = {
            let mut queue = shared.queue.lock().unwrap();
            if let Some(task) = queue.tasks.pop() {
                (Some(task), 0)
            } else if shared.closing.load(Ordering::Acquire) {
                return;
            } else {
                (None, shared.generation.load(Ordering::Relaxed))
            }
        };

        if let Some(task) = task {
            // Consume the closure (including its Memory reference) before signalling completion.
            let result = catch_unwind(AssertUnwindSafe(task));
            if let Err(payload) = result {
                shared.queue.lock().unwrap().panic = Some(payload);
            }
            if shared.remaining.fetch_sub(1, Ordering::SeqCst) == 1
                && shared.caller_parked.load(Ordering::SeqCst)
            {
                let _guard = shared.queue.lock().unwrap();
                shared.done.notify_one();
            }
            continue;
        }

        let mut woke = false;
        for _ in 0..SPIN_ITERS {
            if shared.generation.load(Ordering::Acquire) != seen_gen
                || shared.closing.load(Ordering::Acquire)
            {
                woke = true;
                break;
            }
            std::hint::spin_loop();
        }
        if woke {
            continue;
        }

        let mut queue = shared.queue.lock().unwrap();
        while queue.tasks.is_empty() && !shared.closing.load(Ordering::Acquire) {
            queue.parked_workers += 1;
            queue = shared.ready.wait(queue).unwrap();
            queue.parked_workers -= 1;
        }
        if shared.closing.load(Ordering::Acquire) {
            return;
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            {
                let _guard = shared.queue.lock().unwrap();
                shared.closing.store(true, Ordering::Release);
                shared.generation.fetch_add(1, Ordering::Release);
                shared.ready.notify_all();
            }
            for worker in self.workers.drain(..) {
                worker.join().unwrap();
            }
        }
    }
}
