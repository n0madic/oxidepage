//! What passes between a page and its workers' threads (ADR-0049 D3): owned
//! data in both directions, the account of how much of it is under way, and the
//! signal that ends a worker.

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crossbeam_channel::{Receiver, Sender};
use oxidepage_base::RequestId;
use oxidepage_bindings::{ConsoleMessage, ScriptError, SerializedValue, ValuePreview, WorkerId};
use oxidepage_js::StackFrame;
use oxidepage_net::{NetEvent, NetRequest, ResourceTiming};

/// What a page tells a worker.
pub(super) enum ToWorker {
    /// `worker.postMessage(…)`. The charge goes with the message, so it is
    /// released wherever the message ends up.
    Message(Arc<SerializedValue>, Charge),
    /// Progress of a request the worker asked for, under the worker's number.
    Net(NetEvent),
    /// The Resource Timing entry of such a request.
    Timing(ResourceTiming),
}

/// What a worker tells its page.
pub(super) enum FromWorker {
    /// `self.postMessage(…)`.
    Message(Arc<SerializedValue>),
    Console(ConsoleMessage),
    /// An exception nothing in the worker handled: an `error` event at the
    /// `Worker`, and the page's error if that is not handled either.
    Uncaught(ScriptError),
    /// An error with no event to it: an unhandled rejection, an engine failure.
    Report(ScriptError),
    /// The worker's script could not be run at all; the thread is ending.
    Failed(String),
    /// Start this request. `id` is the worker's own number for it.
    Fetch {
        id: RequestId,
        request: Box<NetRequest>,
    },
    /// Give that request up.
    Abort(RequestId),
    /// Nothing left to wait for after this many of the page's messages.
    Idle {
        handled: u64,
    },
    /// The thread's last word.
    Exited,
}

impl FromWorker {
    /// What this event costs the queue it waits in: everything in it whose
    /// length is up to the script.
    fn bytes(&self) -> usize {
        match self {
            // With the bytes its blobs share: the worker may have dropped every
            // blob over them, and then the queue is what keeps them.
            Self::Message(message) => message.byte_len() + message.shared_len(),
            Self::Console(line) => {
                line.message.len()
                    + line.args.iter().map(ValuePreview::byte_len).sum::<usize>()
                    + line.location.as_ref().map_or(0, StackFrame::byte_len)
            }
            Self::Uncaught(error) | Self::Report(error) => {
                error.message.len()
                    + error.name.as_ref().map_or(0, String::len)
                    + error.stack.iter().map(StackFrame::byte_len).sum::<usize>()
            }
            Self::Failed(reason) => reason.len(),
            Self::Fetch { request, .. } => request_bytes(request),
            Self::Abort(_) | Self::Idle { .. } | Self::Exited => 0,
        }
    }
}

fn request_bytes(request: &NetRequest) -> usize {
    let headers: usize = request
        .headers
        .iter()
        .map(|(name, value)| name.len() + value.len())
        .sum();
    request.method.len()
        + request.url.len()
        + headers
        + request.referrer.as_ref().map_or(0, String::len)
        + request.body.as_ref().map_or(0, Vec::len)
}

/// One event on the page's end of the workers' shared channel.
pub(crate) struct Envelope {
    pub(super) worker: WorkerId,
    pub(super) event: FromWorker,
    /// Held until the event has been dealt with.
    _charge: Option<Charge>,
}

/// Charged for every event on top of its contents: a loop of empty messages
/// fills memory as surely as one large one.
const EVENT_OVERHEAD: usize = 256;

/// The bytes under way in one direction, all of a page's workers together.
pub(super) struct Flow {
    limit: usize,
    used: Mutex<usize>,
    freed: Condvar,
}

impl Flow {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: Mutex::new(0),
            freed: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, usize> {
        // The number is right after every statement that changes it, so a panic
        // elsewhere in a holder's thread does not invalidate it.
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `bytes` more may set out. Anything may when nothing else is
    /// under way, or a message over the limit could never be sent at all.
    fn has_room(&self, used: usize, bytes: usize) -> bool {
        used == 0 || used.saturating_add(bytes) <= self.limit
    }

    fn take(self: &Arc<Self>, used: &mut usize, bytes: usize) -> Charge {
        *used = used.saturating_add(bytes);
        Charge {
            flow: Arc::clone(self),
            bytes,
        }
    }

    /// Accounts for `bytes` plus one event's overhead, or refuses.
    pub(super) fn try_charge(self: &Arc<Self>, bytes: usize) -> Option<Charge> {
        let bytes = bytes.saturating_add(EVENT_OVERHEAD);
        let mut used = self.lock();
        self.has_room(*used, bytes)
            .then(|| self.take(&mut used, bytes))
    }

    /// Accounts for `bytes` plus one event's overhead, waiting for room.
    /// `None` when the worker was stopped, before or while waiting.
    fn charge(self: &Arc<Self>, bytes: usize, stop: &StopSignal) -> Option<Charge> {
        let bytes = bytes.saturating_add(EVENT_OVERHEAD);
        let mut used = self.lock();
        // The signal is read under the lock, and `Stop` takes the lock between
        // raising it and waking the waiters. Without both, a stop could fall
        // between this check and the wait and never be noticed.
        while !stop.is_raised() {
            if self.has_room(*used, bytes) {
                return Some(self.take(&mut used, bytes));
            }
            used = self
                .freed
                .wait(used)
                .unwrap_or_else(PoisonError::into_inner);
        }
        None
    }
}

/// Bytes accounted for in a [`Flow`] until this is dropped.
pub(super) struct Charge {
    flow: Arc<Flow>,
    bytes: usize,
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut used = self.flow.lock();
        *used = used.saturating_sub(self.bytes);
        drop(used);
        self.flow.freed.notify_all();
    }
}

/// The page's end of a worker's stop signal. Dropping it raises the signal,
/// so no way of losing track of a worker leaves its thread running.
pub(super) struct Stop {
    raised: Arc<AtomicBool>,
    /// Never sent on: a receiver whose sender is gone is ready for good, which
    /// is what a thread parked in a `Select` needs.
    _alive: Sender<Infallible>,
    /// The flow this worker may be waiting in.
    outgoing: Arc<Flow>,
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.raised.store(true, Ordering::Release);
        // See `Flow::charge` for why the lock is taken and released here.
        drop(self.outgoing.lock());
        self.outgoing.freed.notify_all();
    }
}

/// The worker's end of its stop signal.
#[derive(Clone)]
pub(super) struct StopSignal {
    raised: Arc<AtomicBool>,
    /// Ready, with a disconnect, once the signal is raised.
    pub(super) gone: Receiver<Infallible>,
}

impl StopSignal {
    pub(super) fn is_raised(&self) -> bool {
        self.raised.load(Ordering::Acquire)
    }
}

/// A stop signal for a worker that sends into `outgoing`.
pub(super) fn stop_signal(outgoing: &Arc<Flow>) -> (Stop, StopSignal) {
    let raised = Arc::new(AtomicBool::new(false));
    let (alive, gone) = crossbeam_channel::bounded(0);
    let stop = Stop {
        raised: Arc::clone(&raised),
        _alive: alive,
        outgoing: Arc::clone(outgoing),
    };
    (stop, StopSignal { raised, gone })
}

/// A worker's way of telling its page something.
#[derive(Clone)]
pub(super) struct PageLink {
    pub(super) worker: WorkerId,
    pub(super) events: Sender<Envelope>,
    pub(super) flow: Arc<Flow>,
    pub(super) stop: StopSignal,
}

impl PageLink {
    /// Sends `event`, waiting while too much is under way. A stopped worker's
    /// events go nowhere.
    ///
    /// Everything script can bring about is charged, not messages alone: a
    /// loop around `console.log` or `fetch` fills the page's queue as well as
    /// one around `postMessage`.
    pub(super) fn send(&self, event: FromWorker) {
        if let Some(charge) = self.flow.charge(event.bytes(), &self.stop) {
            self.push(event, Some(charge));
        }
    }

    /// Sends [`FromWorker::Exited`], which a stopped worker owes its page too:
    /// the thread's place is free only once the page has read it.
    pub(super) fn send_exit(&self) {
        self.push(FromWorker::Exited, None);
    }

    fn push(&self, event: FromWorker, charge: Option<Charge>) {
        // Fails only when the page is gone, and then nobody is owed anything.
        let _ = self.events.send(Envelope {
            worker: self.worker,
            event,
            _charge: charge,
        });
    }
}

/// These go to another thread; a field that could not would have to be caught
/// here rather than at some distant `spawn`.
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<ToWorker>();
    assert_send::<Envelope>();
    assert_send::<PageLink>();
};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_charge_is_released_when_it_is_dropped() {
        let flow = Flow::new(1000);
        let first = flow.try_charge(500).expect("there is room");
        assert!(flow.try_charge(500).is_none());
        drop(first);
        assert!(flow.try_charge(500).is_some());
        assert_eq!(*flow.lock(), 0);
    }

    #[test]
    fn an_oversized_message_goes_out_alone() {
        let flow = Flow::new(1000);
        let small = flow.try_charge(1).expect("there is room");
        assert!(flow.try_charge(1_000_000).is_none());
        drop(small);
        assert!(flow.try_charge(1_000_000).is_some());
    }

    /// Repeated, because what it guards against — a stop raised between the
    /// check and the wait — is a race.
    #[test]
    fn a_stop_wakes_a_worker_waiting_for_room() {
        for _ in 0..200 {
            let flow = Flow::new(1000);
            let _full = flow.try_charge(900).expect("there is room");
            let (stop, signal) = stop_signal(&flow);
            let (done_tx, done) = crossbeam_channel::bounded(1);
            let waiter = Arc::clone(&flow);
            let thread = std::thread::spawn(move || {
                let _ = done_tx.send(waiter.charge(900, &signal).is_none());
            });
            drop(stop);
            assert_eq!(done.recv_timeout(Duration::from_secs(10)), Ok(true));
            thread.join().expect("the waiter ends");
        }
    }

    #[test]
    fn room_wakes_a_waiting_worker() {
        let flow = Flow::new(1000);
        let full = flow.try_charge(900).expect("there is room");
        let (_stop, signal) = stop_signal(&flow);
        let waiter = Arc::clone(&flow);
        let thread = std::thread::spawn(move || waiter.charge(900, &signal).is_some());
        drop(full);
        assert!(thread.join().expect("the waiter ends"));
    }
}
