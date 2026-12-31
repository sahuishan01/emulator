//! Original monotonic ticket futex arbitration and condition variable synchronization.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

#[derive(Clone, Debug)]
pub struct Waiter {
    pub thread_index: usize,
    pub tag: u32,
    pub ticket: u64,
    pub signal: Rc<Cell<bool>>,
    pub mutex_addr: u64,
}

#[derive(Debug, Default)]
pub struct FutexArbitrator {
    next_ticket: u64,
    condvar_queues: BTreeMap<u64, VecDeque<Waiter>>,
    mutex_queues: BTreeMap<u64, VecDeque<Waiter>>,
    address_queues: BTreeMap<u64, VecDeque<Waiter>>,
    /// Thread holding each mutex that has waiters.
    mutex_owners: BTreeMap<u64, usize>,
}

/// A waiter is live while the scheduler still holds its clone of the signal
/// and it has not been signalled. Timed-out or cancelled waits drop that
/// clone; leaving them queued would hand a mutex to a thread that is no
/// longer waiting for it.
fn live(w: &Waiter) -> bool {
    Rc::strong_count(&w.signal) > 1 && !w.signal.get()
}

/// Takes the most urgent waiter: lowest priority number, then longest waiting.
fn most_urgent(queue: &mut VecDeque<Waiter>, urgency: &dyn Fn(usize) -> u8) -> Option<Waiter> {
    let index = queue
        .iter()
        .enumerate()
        .min_by_key(|(_, w)| (urgency(w.thread_index), w.ticket))
        .map(|(index, _)| index)?;
    queue.remove(index)
}

fn prune(queues: &mut BTreeMap<u64, VecDeque<Waiter>>, addr: u64) {
    if let Some(queue) = queues.get_mut(&addr) {
        queue.retain(live);
        if queue.is_empty() {
            queues.remove(&addr);
        }
    }
}

impl FutexArbitrator {
    pub fn wait_condition(
        &mut self,
        thread_index: usize,
        tag: u32,
        key_addr: u64,
        mutex_addr: u64,
    ) -> (Rc<Cell<bool>>, u64) {
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        let signal = Rc::new(Cell::new(false));
        let waiter = Waiter {
            thread_index,
            tag,
            ticket,
            signal: Rc::clone(&signal),
            mutex_addr,
        };
        self.condvar_queues
            .entry(key_addr)
            .or_default()
            .push_back(waiter);
        (signal, ticket)
    }

    pub fn signal_condition(
        &mut self,
        key_addr: u64,
        count: i32,
        urgency: &dyn Fn(usize) -> u8,
    ) -> Vec<Waiter> {
        prune(&mut self.condvar_queues, key_addr);
        let mut woken = Vec::new();
        if let Some(queue) = self.condvar_queues.get_mut(&key_addr) {
            let to_wake = if count <= 0 {
                queue.len()
            } else {
                (count as usize).min(queue.len())
            };
            for _ in 0..to_wake {
                if let Some(waiter) = most_urgent(queue, urgency) {
                    woken.push(waiter);
                }
            }
            if queue.is_empty() {
                self.condvar_queues.remove(&key_addr);
            }
        }
        woken
    }

    pub fn requeue_to_mutex(&mut self, waiter: Waiter) {
        self.mutex_queues
            .entry(waiter.mutex_addr)
            .or_default()
            .push_back(waiter);
    }

    pub fn lock_mutex(
        &mut self,
        thread_index: usize,
        tag: u32,
        mutex_addr: u64,
    ) -> (Rc<Cell<bool>>, u64) {
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        let signal = Rc::new(Cell::new(false));
        let waiter = Waiter {
            thread_index,
            tag,
            ticket,
            signal: Rc::clone(&signal),
            mutex_addr,
        };
        self.mutex_queues
            .entry(mutex_addr)
            .or_default()
            .push_back(waiter);
        (signal, ticket)
    }

    /// Records which thread the waiters of a mutex are waiting for.
    pub fn set_mutex_owner(&mut self, mutex_addr: u64, thread_index: usize) {
        self.mutex_owners.insert(mutex_addr, thread_index);
    }

    /// Every blocked thread with the thread holding the mutex it waits for.
    pub fn blocked_on_owners(&mut self) -> Vec<(usize, usize)> {
        let (queues, owners) = (&self.mutex_queues, &mut self.mutex_owners);
        owners.retain(|addr, _| queues.get(addr).is_some_and(|q| q.iter().any(live)));
        owners
            .iter()
            .flat_map(|(addr, &owner)| {
                queues[addr]
                    .iter()
                    .filter(|w| live(w))
                    .map(move |w| (w.thread_index, owner))
            })
            .collect()
    }

    pub fn unlock_mutex(
        &mut self,
        mutex_addr: u64,
        urgency: &dyn Fn(usize) -> u8,
    ) -> Option<Waiter> {
        prune(&mut self.mutex_queues, mutex_addr);
        self.mutex_owners.remove(&mutex_addr);
        if let Some(queue) = self.mutex_queues.get_mut(&mutex_addr) {
            let waiter = most_urgent(queue, urgency);
            if let Some(ref w) = waiter {
                self.mutex_owners.insert(mutex_addr, w.thread_index);
            }
            if let Some(ref w) = waiter {
                w.signal.set(true);
            }
            if queue.is_empty() {
                self.mutex_queues.remove(&mutex_addr);
            }
            waiter
        } else {
            None
        }
    }

    pub fn has_mutex_waiters(&mut self, mutex_addr: u64) -> bool {
        prune(&mut self.mutex_queues, mutex_addr);
        self.mutex_queues
            .get(&mutex_addr)
            .is_some_and(|q| !q.is_empty())
    }

    pub fn condvar_waiter_count(&mut self, key_addr: u64) -> usize {
        prune(&mut self.condvar_queues, key_addr);
        self.condvar_queues.get(&key_addr).map_or(0, |q| q.len())
    }

    /// Queues the current thread on an address arbiter (svcWaitForAddress).
    pub fn wait_address(&mut self, thread_index: usize, addr: u64) -> Rc<Cell<bool>> {
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        let signal = Rc::new(Cell::new(false));
        self.address_queues
            .entry(addr)
            .or_default()
            .push_back(Waiter {
                thread_index,
                tag: 0,
                ticket,
                signal: Rc::clone(&signal),
                mutex_addr: addr,
            });
        signal
    }

    /// Drops waiters whose wait already ended (timeout or cancellation): the
    /// scheduler released its clone of the signal, so only ours remains.
    fn prune_address(&mut self, addr: u64) {
        prune(&mut self.address_queues, addr);
    }

    /// Number of threads still blocked on `addr`.
    pub fn address_waiter_count(&mut self, addr: u64) -> usize {
        self.prune_address(addr);
        self.address_queues.get(&addr).map_or(0, VecDeque::len)
    }

    /// Wakes up to `count` waiters, most urgent first (`count <= 0` wakes all).
    pub fn signal_address(
        &mut self,
        addr: u64,
        count: i32,
        urgency: &dyn Fn(usize) -> u8,
    ) -> usize {
        self.prune_address(addr);
        let Some(queue) = self.address_queues.get_mut(&addr) else {
            return 0;
        };
        let n = if count <= 0 {
            queue.len()
        } else {
            (count as usize).min(queue.len())
        };
        for _ in 0..n {
            if let Some(waiter) = most_urgent(queue, urgency) {
                waiter.signal.set(true);
            }
        }
        if queue.is_empty() {
            self.address_queues.remove(&addr);
        }
        n
    }
}
