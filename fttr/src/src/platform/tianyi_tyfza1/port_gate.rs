//! Independently expires VPORT liveness while the OMCI owner is blocked.
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Switch = dyn Fn(bool) -> io::Result<()> + Send + Sync;

struct State {
    open: bool,
    deadline: Option<Instant>,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    switch: Box<Switch>,
    cancellation: Arc<AtomicBool>,
}

pub(super) struct PortGate {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    timeout: Duration,
}

impl PortGate {
    pub fn new(
        timeout: Duration,
        cancellation: Arc<AtomicBool>,
        switch: impl Fn(bool) -> io::Result<()> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        switch(false)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                open: false,
                deadline: None,
                stop: false,
            }),
            wake: Condvar::new(),
            switch: Box::new(switch),
            cancellation,
        });
        let monitor = shared.clone();
        let worker = thread::Builder::new()
            .name("tyfza1-port-watch".into())
            .spawn(move || {
                let mut state = monitor.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let expired = state.deadline.is_some_and(|d| Instant::now() >= d);
                    if state.open
                        && (state.stop || expired || monitor.cancellation.load(Ordering::Acquire))
                    {
                        match (monitor.switch)(false) {
                            Ok(()) => {
                                state.open = false;
                                state.deadline = None;
                            }
                            Err(error) => eprintln!("TYFZA1 VPORT watchdog close failed: {error}"),
                        }
                    }
                    if state.stop && !state.open {
                        break;
                    }
                    let wait = state
                        .deadline
                        .map(|d| d.saturating_duration_since(Instant::now()))
                        .unwrap_or(Duration::from_secs(1))
                        .min(Duration::from_secs(1));
                    let wait = if wait.is_zero() {
                        Duration::from_secs(1)
                    } else {
                        wait
                    };
                    state = monitor
                        .wake
                        .wait_timeout(state, wait)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
            timeout,
        })
    }

    pub fn responsive(&self, at: Instant) -> io::Result<bool> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("VPORT gate lock poisoned"))?;
        let deadline = at + self.timeout;
        if state.stop
            || self.shared.cancellation.load(Ordering::Acquire)
            || Instant::now() >= deadline
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "VPORT liveness response expired",
            ));
        }
        let opened = !state.open;
        if opened {
            state.open = true;
            state.deadline = Some(Instant::now());
            if let Err(error) = (self.shared.switch)(true) {
                self.shared.wake.notify_one();
                return Err(error);
            }
        }
        state.deadline = Some(deadline);
        self.shared.wake.notify_one();
        Ok(opened)
    }

    pub fn close(&self) -> io::Result<()> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("VPORT gate lock poisoned"))?;
        if state.open {
            state.deadline = Some(Instant::now());
            self.shared.wake.notify_one();
            (self.shared.switch)(false)?;
            state.open = false;
            state.deadline = None;
        }
        Ok(())
    }

    pub fn is_open(&self) -> bool {
        self.shared.state.lock().is_ok_and(|state| state.open)
    }
}

impl Drop for PortGate {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stop = true;
        self.shared.wake.notify_one();
        drop(state);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
