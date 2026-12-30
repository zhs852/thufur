//! A drive's I/O thread. Controllers hand it the commands the guest issues,
//! so no vCPU thread waits for a disk and the controller's registers stay
//! readable meanwhile; each command completes under its controller's lock
//! from this thread. Jobs run one at a time, in the order given.
use std::{
    io,
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
};

type Job = Box<dyn FnOnce() + Send>;

pub struct Worker {
    jobs: Option<mpsc::Sender<Job>>,
    queued: Arc<(Mutex<usize>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn new(name: &str) -> io::Result<Self> {
        let (jobs, receiver) = mpsc::channel::<Job>();
        let queued = Arc::new((Mutex::new(0), Condvar::new()));
        let finished = Arc::clone(&queued);
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            for job in receiver {
                job();
                let (count, idle) = &*finished;
                *count.lock().unwrap() -= 1;
                idle.notify_all();
            }
        })?;
        Ok(Self {
            jobs: Some(jobs),
            queued,
            thread: Some(thread),
        })
    }

    pub fn run(&self, job: impl FnOnce() + Send + 'static) {
        *self.queued.0.lock().unwrap() += 1;
        // The receiver lives as long as the sender, which only drop takes.
        let _ = self.jobs.as_ref().unwrap().send(Box::new(job));
    }

    /// Waits until every job given so far has finished, as a save or an
    /// unplug needs before it reads the device or its disk.
    pub fn drain(&self) {
        let (count, idle) = &*self.queued;
        drop(idle.wait_while(count.lock().unwrap(), |count| *count > 0));
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.jobs.take());
        // A job may hold the last reference to the worker's device, which
        // then drops here on the worker's own thread, as it finishes.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}
