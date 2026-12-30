use ash::vk;
use std::{
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{Builder, JoinHandle},
};

type Job = Box<dyn FnOnce(bool) + Send>;

type Left = Arc<(Mutex<usize>, Condvar)>;

pub struct Waiter {
    jobs: Option<mpsc::Sender<(u64, Job)>>,
    thread: Option<JoinHandle<()>>,
    left: Left,
}

impl Waiter {
    pub fn new(device: ash::Device, timeline: vk::Semaphore) -> Result<Self, vk::Result> {
        let (jobs, queue) = mpsc::channel::<(u64, Job)>();
        let left = Left::default();
        let done = left.clone();
        let run = move || {
            for (value, job) in queue {
                let (semaphores, values) = ([timeline], [value]);
                let info = vk::SemaphoreWaitInfo::default()
                    .semaphores(&semaphores)
                    .values(&values);
                // SAFETY: The device and the semaphore outlive the thread,
                // which `stop` joins, and `value` was submitted.
                job(unsafe { device.wait_semaphores(&info, u64::MAX) }.is_ok());
                *done.0.lock().unwrap() -= 1;
                done.1.notify_all();
            }
        };
        let thread = Builder::new()
            .name("Vulkan completion".into())
            .spawn(run)
            .map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
            left,
        })
    }

    /// Callers must push `value` in submission order; the waiter blocks on each in FIFO order.
    pub fn push(&self, value: u64, job: impl FnOnce(bool) + Send + 'static) {
        *self.left.0.lock().unwrap() += 1;
        let jobs = self.jobs.as_ref().expect("the waiter runs");
        jobs.send((value, Box::new(job))).expect("the waiter runs");
    }

    pub fn settle(&self) {
        let left = self.left.0.lock().unwrap();
        drop(self.left.1.wait_while(left, |left| *left != 0).unwrap());
    }

    pub fn stop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
