//! Bound the lifetime between native windows and the authenticated launch
//! broker. Dormancy retains no pane, GUI state, watcher or engine.
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
};

type Delivery<T> = Box<dyn FnMut(T) -> Result<(), T> + Send>;

struct State<T> {
    queued: VecDeque<T>,
    deliver: Option<Delivery<T>>,
    stopping: bool,
    stopped: bool,
}

pub(crate) struct Inbox<T> {
    shared: Arc<(Mutex<State<T>>, Condvar)>,
    capacity: usize,
}

impl<T> Clone for Inbox<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            capacity: self.capacity,
        }
    }
}

impl<T> Inbox<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(State {
                    queued: VecDeque::new(),
                    deliver: None,
                    stopping: false,
                    stopped: false,
                }),
                Condvar::new(),
            )),
            capacity,
        }
    }

    pub(crate) fn accept(&self, item: T) -> Result<(), T> {
        let (lock, wake) = &*self.shared;
        let Ok(mut state) = lock.lock() else {
            return Err(item);
        };
        if state.stopped || state.stopping {
            return Err(item);
        }
        let item = if state.queued.is_empty()
            && let Some(deliver) = &mut state.deliver
        {
            match deliver(item) {
                Ok(()) => return Ok(()),
                Err(item) => item,
            }
        } else {
            item
        };
        if state.queued.len() >= self.capacity {
            return Err(item);
        }
        state.queued.push_back(item);
        wake.notify_one();
        Ok(())
    }

    pub(crate) fn attach(
        &self,
        deliver: impl FnMut(T) -> Result<(), T> + Send + 'static,
    ) -> anyhow::Result<Desktop<T>> {
        let (lock, _) = &*self.shared;
        let mut state = lock
            .lock()
            .map_err(|_| anyhow::anyhow!("Launch inbox unavailable"))?;
        anyhow::ensure!(
            !state.stopped && !state.stopping && state.deliver.is_none(),
            "Launch desktop already active or stopped"
        );
        state.deliver = Some(Box::new(deliver));
        while let Some(item) = state.queued.pop_front() {
            if let Err(item) = state.deliver.as_mut().expect("just attached")(item) {
                state.queued.push_front(item);
                break;
            }
        }
        Ok(Desktop {
            inbox: self.clone(),
        })
    }

    /// A native shortcut callback must never wait for a lock or perform I/O.
    pub(crate) fn try_accept_idle(&self, item: T) -> bool {
        let (lock, wake) = &*self.shared;
        let Ok(mut state) = lock.try_lock() else {
            return false;
        };
        if state.deliver.is_some()
            || state.stopped
            || state.stopping
            || state.queued.len() >= self.capacity
        {
            return false;
        }
        state.queued.push_back(item);
        wake.notify_one();
        true
    }

    pub(crate) fn next(&self) -> anyhow::Result<Option<T>> {
        let (lock, wake) = &*self.shared;
        let error = |_| anyhow::anyhow!("Launch inbox unavailable");
        let mut state = lock.lock().map_err(error)?;
        anyhow::ensure!(state.deliver.is_none(), "Launch desktop still active");
        loop {
            if state.stopped {
                return Ok(None);
            }
            if let Some(item) = state.queued.pop_front() {
                return Ok(Some(item));
            }
            state = wake.wait(state).map_err(error)?;
        }
    }

    // Explicit exit only while dormant and no accepted request would be
    // discarded. A live desktop must use its ordinary Dirty/job close review.
    pub(crate) fn begin_stop_idle(&self) -> Option<StopIdle<T>> {
        let (lock, _) = &*self.shared;
        let Ok(mut state) = lock.lock() else {
            return None;
        };
        if state.stopped || state.stopping || state.deliver.is_some() || !state.queued.is_empty() {
            return None;
        }
        state.stopping = true;
        Some(StopIdle {
            inbox: self.clone(),
        })
    }

    pub(crate) fn accepting(&self) -> bool {
        self.shared
            .0
            .lock()
            .is_ok_and(|state| !state.stopped && !state.stopping)
    }

    // Send the stop acknowledgement before waking the main thread; waking
    // first could drop the IPC runtime before the waiting client gets a reply.
    fn finish_stop(&self) {
        let (lock, wake) = &*self.shared;
        if let Ok(mut state) = lock.lock()
            && state.stopping
        {
            state.stopped = true;
            wake.notify_one();
        }
    }
}

pub(crate) struct StopIdle<T> {
    inbox: Inbox<T>,
}

impl<T> Drop for StopIdle<T> {
    fn drop(&mut self) {
        self.inbox.finish_stop();
    }
}

pub(crate) struct Desktop<T> {
    inbox: Inbox<T>,
}

impl<T> Drop for Desktop<T> {
    fn drop(&mut self) {
        let (lock, _) = &*self.inbox.shared;
        if let Ok(mut state) = lock.lock() {
            state.deliver = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_desktop_receives_each_accepted_request_and_can_release_resources() {
        let inbox = Inbox::new(2);
        inbox.accept("cold").unwrap();
        inbox.accept("concurrent").unwrap();
        assert!(inbox.accept("overflow").is_err());
        assert!(inbox.begin_stop_idle().is_none());
        assert_eq!(inbox.next().unwrap(), Some("cold"));
        let (tx, rx) = std::sync::mpsc::channel();
        let desktop = inbox
            .attach(move |request| tx.send(request).map_err(|e| e.0))
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), "concurrent");
        assert!(inbox.begin_stop_idle().is_none());
        assert!(inbox.attach(|_| Ok(())).is_err());
        inbox.accept("visible").unwrap();
        assert_eq!(rx.try_recv().unwrap(), "visible");
        assert!(rx.try_recv().is_err());
        drop(rx);
        // A provably undelivered request during shutdown remains queued.
        inbox.accept("during-close").unwrap();
        drop(desktop);
        assert_eq!(inbox.next().unwrap(), Some("during-close"));
        let reopened = inbox.attach(|_| Ok(())).unwrap();
        assert!(!inbox.try_accept_idle("native action for visible desktop"));
        drop(reopened);
        assert!(inbox.try_accept_idle("native wake"));
        assert_eq!(inbox.next().unwrap(), Some("native wake"));
        let shutdown = inbox.begin_stop_idle().unwrap();
        assert!(!inbox.accepting());
        assert!(!inbox.try_accept_idle("while stopping"));
        drop(shutdown);
        assert_eq!(inbox.next().unwrap(), None);
        assert!(inbox.accept("after-stop").is_err());
    }
}
