use std::any::Any;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

pub(crate) type Task = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    tasks: Vec<Task>,
    pending: usize,
    panic: Option<Box<dyn Any + Send>>,
    closing: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    done: Condvar,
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
            queue.pending = tasks.len();
            queue.tasks = tasks;
            shared.ready.notify_all();
        }
        let panic = catch_unwind(AssertUnwindSafe(caller_task)).err();
        let queue = shared.queue.lock().unwrap();
        let mut queue = shared.done.wait_while(queue, |q| q.pending != 0).unwrap();
        let panic = panic.or(queue.panic.take());
        drop(queue);
        if let Some(payload) = panic {
            resume_unwind(payload);
        }
    }
}

fn worker(shared: &Shared) {
    let mut queue = shared.queue.lock().unwrap();
    loop {
        queue = shared
            .ready
            .wait_while(queue, |q| q.tasks.is_empty() && !q.closing)
            .unwrap();
        if queue.closing {
            return;
        }
        let task = queue.tasks.pop().unwrap();
        drop(queue);
        // Consume the closure (including its Memory reference) before signalling completion.
        let result = catch_unwind(AssertUnwindSafe(task));
        queue = shared.queue.lock().unwrap();
        if let Err(payload) = result {
            queue.panic = Some(payload);
        }
        queue.pending -= 1;
        if queue.pending == 0 {
            shared.done.notify_one();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            shared.queue.lock().unwrap().closing = true;
            shared.ready.notify_all();
            for worker in self.workers.drain(..) {
                worker.join().unwrap();
            }
        }
    }
}
