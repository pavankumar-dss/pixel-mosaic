//! Who gets in: a per-client hourly limit, and a first-come first-served line for the CPU.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub struct Queue {
    max_running: usize,
    max_waiting: usize,
    line: watch::Sender<Line>,
}

#[derive(Default)]
struct Line {
    running: usize,
    waiting: VecDeque<u64>,
    next_id: u64,
}

/// A place in line, or a running slot once `position` is 0. Dropping it gives the place up.
pub struct Ticket {
    id: u64,
    queue: Arc<Queue>,
    line: watch::Receiver<Line>,
}

impl Queue {
    pub fn new(max_running: usize, max_waiting: usize) -> Arc<Self> {
        Arc::new(Queue { max_running, max_waiting, line: watch::Sender::default() })
    }

    /// `None` when the line is full.
    pub fn enter(self: &Arc<Self>) -> Option<Ticket> {
        let mut id = None;
        self.line.send_modify(|line| {
            if line.running < self.max_running {
                line.running += 1;
            } else if line.waiting.len() < self.max_waiting {
                line.waiting.push_back(line.next_id);
            } else {
                return;
            }
            id = Some(line.next_id);
            line.next_id += 1;
        });
        Some(Ticket { id: id?, queue: self.clone(), line: self.line.subscribe() })
    }
}

impl Ticket {
    /// 1 is next in line, 0 is running.
    pub fn position(&mut self) -> usize {
        let line = self.line.borrow_and_update();
        line.waiting.iter().position(|&id| id == self.id).map_or(0, |i| i + 1)
    }

    /// Waits until the line has moved since the last `position`.
    pub async fn moved(&mut self) {
        self.line.changed().await.expect("the queue outlives its tickets");
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.queue.line.send_modify(|line| {
            if let Some(i) = line.waiting.iter().position(|&id| id == self.id) {
                line.waiting.remove(i);
            } else if line.waiting.pop_front().is_none() {
                line.running -= 1;
            } // else the slot passed straight to the next in line
        });
    }
}

const WINDOW: Duration = Duration::from_secs(3600);
const MAX_CLIENTS: usize = 100_000;

/// Fixed one-hour windows, each starting at the client's first request.
pub struct RateLimiter {
    limit: u32,
    clients: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    pub fn new(limit: u32) -> Self {
        RateLimiter { limit, clients: Mutex::default() }
    }

    pub fn allow(&self, client: String, now: Instant) -> bool {
        let mut clients = self.clients.lock().unwrap();
        if clients.len() >= MAX_CLIENTS && !clients.contains_key(&client) {
            clients.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
            if clients.len() >= MAX_CLIENTS {
                let evicted = clients.keys().next().cloned().unwrap();
                clients.remove(&evicted);
            }
        }
        let (start, count) = clients.entry(client).or_insert((now, 0));
        if now.duration_since(*start) >= WINDOW {
            (*start, *count) = (now, 0);
        }
        *count = count.saturating_add(1);
        *count <= self.limit
    }
}

/// IPv6 clients usually own a whole /64, so they are limited as one.
pub fn rate_limit_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.segments();
            format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_forms_moves_and_fills() {
        let queue = Queue::new(2, 2);
        let mut t: Vec<_> = (0..4).map(|_| queue.enter().unwrap()).collect();
        assert_eq!(t.iter_mut().map(Ticket::position).collect::<Vec<_>>(), [0, 0, 1, 2]);
        assert!(queue.enter().is_none(), "line is full");

        t.remove(0);
        assert_eq!(t.iter_mut().map(Ticket::position).collect::<Vec<_>>(), [0, 0, 1]);
        t.clear();
        assert_eq!(queue.line.borrow().running, 0);
    }

    #[tokio::test]
    async fn leaving_the_line_moves_the_rest_up_without_freeing_a_slot() {
        let queue = Queue::new(1, 5);
        let running = queue.enter().unwrap();
        let leaver = queue.enter().unwrap();
        let mut stayer = queue.enter().unwrap();
        assert_eq!(stayer.position(), 2);

        drop(leaver);
        stayer.moved().await;
        assert_eq!(stayer.position(), 1);
        drop(running);
        stayer.moved().await;
        assert_eq!(stayer.position(), 0);
    }

    #[test]
    fn limit_is_per_client_and_resets_after_an_hour() {
        let limiter = RateLimiter::new(2);
        let start = Instant::now();
        let allow = |client: &str, at| limiter.allow(client.into(), start + Duration::from_secs(at));
        assert_eq!([allow("a", 0), allow("a", 1), allow("a", 2), allow("b", 2)], [true, true, false, true]);
        assert!(!allow("a", 3599));
        assert!(allow("a", 3600));
    }

    #[test]
    fn rate_limit_keys() {
        let key = |ip: &str| rate_limit_key(ip.parse().unwrap());
        assert_eq!(key("103.203.36.133"), "103.203.36.133");
        assert_eq!(key("::ffff:103.203.36.133"), "103.203.36.133");
        assert_eq!(key("2401:4900:1c2a:5d10:1111:2222:3333:4444"), "2401:4900:1c2a:5d10::/64");
        assert_eq!(key("2401:4900:1c2a:5d10:aaaa:bbbb:cccc:dddd"), "2401:4900:1c2a:5d10::/64");
    }
}
