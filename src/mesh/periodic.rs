//! The node's background loops that run a body on a fixed period until cancelled.

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::time::interval;
use tokio_util::sync::CancellationToken;

/// Whether the interval's first tick, which tokio fires at once, runs the body.
#[derive(Clone, Copy)]
pub(crate) enum FirstTick {
    Run,
    Skip,
}

/// Runs `tick` every `every` until `cancel` fires or a tick returns `Break`. A tick's
/// body runs to the end once started; cancelling is seen between ticks.
pub(crate) async fn run_periodic<F, Fut>(
    every: Duration,
    first: FirstTick,
    cancel: CancellationToken,
    mut tick: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = ControlFlow<()>>,
{
    let mut ticks = interval(every);
    if let FirstTick::Skip = first {
        ticks.tick().await;
    }
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = ticks.tick() => {}
        }
        if tick().await.is_break() {
            break;
        }
    }
}

/// Returns the loop future for the caller to spawn. Each tick upgrades `owner` for that
/// tick's body only, so the loop never keeps it alive, and the first tick that finds it
/// gone ends the loop.
pub(crate) async fn spawn_periodic<T, F, Fut>(
    every: Duration,
    first: FirstTick,
    owner: Weak<T>,
    cancel: CancellationToken,
    mut body: F,
) where
    F: FnMut(Arc<T>) -> Fut,
    Fut: Future<Output = ()>,
{
    run_periodic(every, first, cancel, move || {
        let tick = owner.upgrade().map(&mut body);
        async move {
            let Some(tick) = tick else {
                return ControlFlow::Break(());
            };
            tick.await;
            ControlFlow::Continue(())
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::sleep;

    const PERIOD: Duration = Duration::from_secs(10);

    fn counting(first: FirstTick, cancel: &CancellationToken) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        tokio::spawn(run_periodic(PERIOD, first, cancel.clone(), {
            let count = Arc::clone(&count);
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                std::future::ready(ControlFlow::Continue(()))
            }
        }));
        count
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_tick_runs_the_body_only_when_asked() {
        let cancel = CancellationToken::new();
        let run = counting(FirstTick::Run, &cancel);
        let skip = counting(FirstTick::Skip, &cancel);

        sleep(PERIOD / 2).await;
        assert_eq!(run.load(Ordering::SeqCst), 1);
        assert_eq!(skip.load(Ordering::SeqCst), 0);

        sleep(PERIOD).await;
        assert_eq!(run.load(Ordering::SeqCst), 2);
        assert_eq!(skip.load(Ordering::SeqCst), 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_ends_the_loop_before_another_tick() {
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(run_periodic(PERIOD, FirstTick::Skip, cancel.clone(), {
            let count = Arc::clone(&count);
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                std::future::ready(ControlFlow::Continue(()))
            }
        }));

        sleep(PERIOD + PERIOD / 2).await;
        cancel.cancel();
        task.await.unwrap();
        sleep(PERIOD * 3).await;

        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_owner_is_held_only_while_its_tick_runs() {
        let owner = Arc::new(());
        let held_during = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let task = tokio::spawn(spawn_periodic(
            PERIOD,
            FirstTick::Skip,
            Arc::downgrade(&owner),
            CancellationToken::new(),
            {
                let held_during = Arc::clone(&held_during);
                move |owner| {
                    held_during.lock().push(Arc::strong_count(&owner));
                    std::future::ready(())
                }
            },
        ));

        sleep(PERIOD * 2 + PERIOD / 2).await;
        assert_eq!(*held_during.lock(), [2, 2]);
        assert_eq!(Arc::strong_count(&owner), 1);

        drop(owner);
        task.await.unwrap();
        assert_eq!(
            held_during.lock().len(),
            2,
            "no tick ran once the owner was gone"
        );
    }
}
