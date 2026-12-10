//! Shared timing and progress checks for the hardware watchdog.
use core::cell::Cell;
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, signal::Signal};
use embassy_time::{Duration, Timer};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub const TIMEOUT: Duration = Duration::from_secs(10 * 60);

// All participants are polled by the same repeater future.
#[derive(Default)]
pub(crate) struct Health {
    radio_checked: Signal<NoopRawMutex, ()>,
    radio_start_failed: Cell<bool>,
    handler_probe: Signal<NoopRawMutex, ()>,
    handler_checked: Signal<NoopRawMutex, ()>,
}

impl Health {
    pub(crate) fn radio_progress(&self) {
        if !self.radio_checked.signaled() {
            self.radio_checked.signal(());
        }
    }

    pub(crate) fn radio_start_failed(&self) {
        self.radio_start_failed.set(true);
        self.radio_progress();
    }

    pub(crate) async fn answer_handler_probe(&self) {
        self.handler_probe.wait().await;
        self.handler_checked.signal(());
    }

    async fn check(&self) {
        // Discard progress from before this check.
        self.radio_checked.reset();
        self.handler_probe.signal(());
        if !self.radio_start_failed.get() {
            self.radio_checked.wait().await;
        }
        self.handler_checked.wait().await;
    }

    pub(crate) async fn monitor(&self, feed: &mut impl FnMut()) -> ! {
        loop {
            Timer::after(CHECK_INTERVAL).await;
            self.check().await;
            feed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use embassy_futures::block_on;

    #[test]
    fn each_check_requires_fresh_progress_from_both_loops() {
        let health = Health::default();
        let mut cx = Context::from_waker(Waker::noop());

        health.radio_progress();
        let mut first = pin!(health.check());
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Pending);
        block_on(health.answer_handler_probe());
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Pending);
        health.radio_progress();
        assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(()));

        let mut second = pin!(health.check());
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Pending);
        health.radio_progress();
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Pending);
        block_on(health.answer_handler_probe());
        assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(()));
    }

    #[test]
    fn explicit_radio_start_failure_keeps_the_handler_monitored() {
        let health = Health::default();
        let mut cx = Context::from_waker(Waker::noop());

        let mut check = pin!(health.check());
        assert_eq!(check.as_mut().poll(&mut cx), Poll::Pending);
        health.radio_start_failed();
        assert_eq!(check.as_mut().poll(&mut cx), Poll::Pending);
        block_on(health.answer_handler_probe());
        assert_eq!(check.as_mut().poll(&mut cx), Poll::Ready(()));

        let mut next = pin!(health.check());
        assert_eq!(next.as_mut().poll(&mut cx), Poll::Pending);
        block_on(health.answer_handler_probe());
        assert_eq!(next.as_mut().poll(&mut cx), Poll::Ready(()));
    }
}
