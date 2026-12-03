//! Drive one bounded slice with an injected sampler and a monotonic clock.

use std::io;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::source::{Sample, Source};
use crate::STOPPING;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum End {
    Time,
    Gone,
    AlarmLimit,
}

pub(super) fn run(
    source: &mut impl Source,
    interval: Duration,
    deadline: Instant,
    mut observe: impl FnMut(Sample) -> io::Result<Option<End>>,
) -> io::Result<End> {
    let mut next = Instant::now();
    while next < deadline && !STOPPING.load(Ordering::Relaxed) {
        while Instant::now() < next && !STOPPING.load(Ordering::Relaxed) {
            std::thread::sleep(
                next.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100)),
            );
        }
        if Instant::now() >= deadline || STOPPING.load(Ordering::Relaxed) {
            break;
        }
        let started = Instant::now();
        let sample = source.sample()?;
        let gone = sample.gone;
        if let Some(end) = observe(sample)? {
            return Ok(end);
        }
        if gone {
            return Ok(End::Gone);
        }
        next = (started + interval).max(Instant::now());
    }
    Ok(End::Time)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gone_sample_ends_the_slice_before_the_next_reading() {
        struct Gone;
        impl Source for Gone {
            fn sample(&mut self) -> io::Result<Sample> {
                Ok(Sample {
                    gone: true,
                    ..Sample::default()
                })
            }
        }
        let mut samples = 0;
        let interval = Duration::from_secs(1);
        let result = run(&mut Gone, interval, Instant::now() + interval, |sample| {
            samples += 1;
            assert!(sample.gone);
            Ok(None)
        })
        .unwrap();
        assert!(matches!(result, End::Gone));
        assert_eq!(samples, 1);
    }
}
