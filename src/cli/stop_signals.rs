use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Notify;

use super::run_groups::RunGroups;

const FORCE_AFTER: Duration = Duration::from_secs(2);

const A_CLEAN_EXIT_IS_FORCED_AFTER: Duration = Duration::from_secs(10);

const EXIT_WHEN_A_SIGNAL_FORCES_IT: i32 = 130;

const A_STALLED_TERMINAL_IS_LEFT_AFTER: Duration = Duration::from_millis(200);

#[derive(Clone, Default)]
pub(super) struct StopRequest(Arc<Notify>);

impl StopRequest {
    pub(super) fn request(&self) {
        self.0.notify_one();
    }

    pub(super) async fn requested(&self) {
        self.0.notified().await;
    }
}

pub(super) fn listen(groups: RunGroups) -> StopRequest {
    let stop = StopRequest::default();
    tokio::spawn(hear(stop.clone(), groups));
    stop
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Heard {
    Stop,
    AlreadyStopping,
    Force,
}

fn heard(since_first: Option<Duration>) -> Heard {
    match since_first {
        None => Heard::Stop,
        Some(elapsed) if elapsed < FORCE_AFTER => Heard::AlreadyStopping,
        Some(_) => Heard::Force,
    }
}

async fn hear(stop: StopRequest, groups: RunGroups) {
    let (Ok(mut interrupt), Ok(mut terminate), Ok(mut hangup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return;
    };
    let mut first: Option<Instant> = None;
    loop {
        let overdue = async {
            match first {
                Some(at) => {
                    let due = tokio::time::Instant::from_std(at + A_CLEAN_EXIT_IS_FORCED_AFTER);
                    tokio::time::sleep_until(due).await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
            () = overdue => force(&groups),
        }
        match heard(first.map(|at| at.elapsed())) {
            Heard::Stop => {
                first = Some(Instant::now());
                stop.request();
            }
            Heard::AlreadyStopping => {}
            Heard::Force => force(&groups),
        }
    }
}

fn force(groups: &RunGroups) -> ! {
    groups.kill_left();
    let restoring = std::thread::spawn(super::console::restore_terminal);
    let deadline = Instant::now() + A_STALLED_TERMINAL_IS_LEFT_AFTER;
    while !restoring.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::process::exit(EXIT_WHEN_A_SIGNAL_FORCES_IT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_signal_stops_those_of_the_next_two_seconds_join_it_and_a_later_one_forces() {
        let ms = Duration::from_millis;
        for (since_first, expected) in [
            (None, Heard::Stop),
            (Some(Duration::ZERO), Heard::AlreadyStopping),
            (Some(ms(1)), Heard::AlreadyStopping),
            (Some(FORCE_AFTER - ms(1)), Heard::AlreadyStopping),
            (Some(FORCE_AFTER), Heard::Force),
            (Some(FORCE_AFTER + ms(1)), Heard::Force),
        ] {
            assert_eq!(heard(since_first), expected, "{since_first:?}");
        }
    }
}
