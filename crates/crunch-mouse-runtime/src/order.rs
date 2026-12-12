//! Admission order for a window and its optional cursor. Never hold the queue mutex across I/O.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crunch_mouse_core::{CoreError, WindowId};

struct Request {
    window: WindowId,
    cursor: Option<String>,
}

impl Request {
    fn conflicts(&self, other: &Self) -> bool {
        self.window == other.window || (self.cursor.is_some() && self.cursor == other.cursor)
    }
}

#[derive(Default)]
pub(crate) struct Order {
    requests: Mutex<VecDeque<Arc<Request>>>,
    changed: Condvar,
}

pub(crate) struct Turn<'a> {
    order: &'a Order,
    request: Arc<Request>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut queue = self.order.requests.lock().unwrap();
        queue.retain(|item| !Arc::ptr_eq(item, &self.request));
        self.order.changed.notify_all();
    }
}

impl Order {
    pub fn enter(&self, window: WindowId, cursor: Option<&str>) -> Turn<'_> {
        self.enter_checked(window, cursor, None)
            .expect("unconditional admission")
    }

    pub fn enter_checked(
        &self,
        window: WindowId,
        cursor: Option<&str>,
        check: Option<&dyn Fn() -> Result<(), CoreError>>,
    ) -> Result<Turn<'_>, CoreError> {
        let turn = Turn {
            order: self,
            request: Arc::new(Request {
                window,
                cursor: cursor.map(str::to_owned),
            }),
        };
        let mut queue = self.requests.lock().unwrap();
        queue.push_back(Arc::clone(&turn.request));
        // An earlier waiter also reserves its place. Acquiring two independent locks in
        // succession would allow a later request to overtake one blocked on its cursor.
        while queue
            .iter()
            .take_while(|item| !Arc::ptr_eq(item, &turn.request))
            .any(|item| item.conflicts(&turn.request))
        {
            if let Some(validate) = check {
                // A stop can interrupt even if the previous call is blocked inside an OS API.
                let (guard, _) = self
                    .changed
                    .wait_timeout(queue, Duration::from_millis(25))
                    .unwrap();
                drop(guard);
                validate()?;
                queue = self.requests.lock().unwrap();
            } else {
                queue = self.changed.wait(queue).unwrap();
            }
        }
        drop(queue);
        if let Some(validate) = check {
            validate()?;
        }
        Ok(turn)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Instant};

    #[test]
    fn different_windows_progress_without_overtaking_a_waiting_cursor() {
        let order = Order::default();
        let first = WindowId::new(1, 5, 6);
        let second = WindowId::new(2, 5, 6);
        let independent = WindowId::new(3, 5, 6);
        let (send, receive) = mpsc::channel();
        let wait_len = |n| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while order.len() < n && Instant::now() < deadline {
                thread::yield_now();
            }
            assert_eq!(order.len(), n);
        };
        thread::scope(|scope| {
            let blocked = order.enter(first, Some("a"));
            scope.spawn(|| {
                let _turn = order.enter(second, Some("a"));
                send.send(1).unwrap();
            });
            wait_len(2);
            scope.spawn(|| {
                let _turn = order.enter(second, Some("b"));
                send.send(2).unwrap();
            });
            wait_len(3);
            assert!(order
                .enter_checked(independent, Some("c"), Some(&|| Ok(())))
                .is_ok());
            assert!(receive.try_recv().is_err());
            drop(blocked);
            assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
            assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        });
        assert_eq!(order.len(), 0);
    }
}
