use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct FrameClock {
    requested: AtomicU64,
    published: AtomicU64,
    waiting: AtomicBool,
    vsync: AtomicBool,
}

impl Default for FrameClock {
    fn default() -> Self {
        Self {
            requested: AtomicU64::new(1),
            published: AtomicU64::new(0),
            waiting: AtomicBool::new(false),
            vsync: AtomicBool::new(false),
        }
    }
}

impl FrameClock {
    pub fn tick(&self) -> bool {
        self.requested.fetch_add(1, Ordering::Release);
        self.waiting.swap(false, Ordering::AcqRel) || self.vsync.load(Ordering::Acquire)
    }

    pub fn refresh_count(&self) -> u64 {
        self.requested.load(Ordering::Acquire)
    }

    pub fn set_vsync_enabled(&self, enabled: bool) -> bool {
        self.vsync.swap(enabled, Ordering::AcqRel)
    }

    pub(crate) fn request(&self) -> Option<u64> {
        self.waiting.store(true, Ordering::Release);
        let requested = self.requested.load(Ordering::Acquire);
        if requested == self.published.load(Ordering::Acquire) {
            None
        } else {
            self.waiting.store(false, Ordering::Release);
            Some(requested)
        }
    }

    pub(crate) fn publish(&self, requested: u64) {
        self.published.store(requested, Ordering::Release);
    }

    pub(crate) fn wait(&self) {
        self.waiting.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::FrameClock;

    #[test]
    fn guest_vsync_wakes_even_without_a_changed_frame() {
        let clock = FrameClock::default();
        let first = clock.refresh_count();
        assert!(!clock.set_vsync_enabled(true));
        assert!(clock.tick());
        assert!(clock.tick());
        assert_eq!(clock.refresh_count(), first + 2);
        assert!(clock.set_vsync_enabled(false));
        assert!(!clock.tick());
    }

    #[test]
    fn first_frame_is_immediate_and_later_frames_follow_ticks() {
        let clock = FrameClock::default();
        let first = clock.request().unwrap();
        clock.publish(first);
        assert_eq!(clock.request(), None);
        assert!(clock.tick());
        let second = clock.request().unwrap();
        assert_ne!(first, second);
        clock.publish(second);
        assert_eq!(clock.request(), None);
    }

    #[test]
    fn failed_publication_can_retry_without_another_tick() {
        let clock = FrameClock::default();
        let request = clock.request().unwrap();
        assert_eq!(clock.request(), Some(request));
        clock.publish(request);
        assert_eq!(clock.request(), None);
    }

    #[test]
    fn ticks_during_a_copy_are_not_consumed_by_that_copy() {
        let clock = FrameClock::default();
        let first = clock.request().unwrap();
        assert!(!clock.tick());
        assert!(!clock.tick());
        clock.publish(first);
        let latest = clock.request().unwrap();
        assert_eq!(latest, first + 2);
        clock.publish(latest);
        assert_eq!(clock.request(), None);
    }

    #[test]
    fn idle_ticks_do_not_wake_the_vmm_or_build_a_frame_queue() {
        let clock = FrameClock::default();
        clock.publish(clock.request().unwrap());
        for _ in 0..120 {
            assert!(!clock.tick());
        }
        let latest = clock.request().unwrap();
        clock.publish(latest);
        assert_eq!(clock.request(), None);
        assert!(clock.tick());
        assert!(!clock.tick());
    }

    #[test]
    fn a_tick_racing_a_request_cannot_lose_the_wake() {
        use std::sync::{
            Barrier,
            atomic::{AtomicBool, Ordering},
        };

        let clock = FrameClock::default();
        clock.publish(clock.request().unwrap());
        let barrier = Barrier::new(2);
        let woke = AtomicBool::new(false);
        let mut lost = false;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..1000 {
                    barrier.wait();
                    woke.store(clock.tick(), Ordering::Release);
                    barrier.wait();
                }
            });
            for _ in 0..1000 {
                barrier.wait();
                let request = clock.request();
                barrier.wait();
                lost |= request.is_none() && !woke.load(Ordering::Acquire);
                clock.publish(clock.request().unwrap());
            }
        });
        assert!(!lost);
    }
}
