//! Cooperative metadata-read pacing for DSM kernels without PSI.
use crate::btrfs::search::{SearchRange, used_bytes};
use crate::btrfs::source::{MetadataSource, RawBatch, SourceError};
use crate::resource::{Clock, SystemClock, YIELD_SLICE};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_millis(250);
const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy)]
struct Counters {
    io_ms: u64,
    weighted_ms: u64,
}

type DiskStats = HashMap<OsString, Counters>;

fn diskstats(text: &str, devices: &HashSet<OsString>) -> DiskStats {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.nth(2)?;
            if !devices.contains(OsStr::new(name)) {
                return None;
            }
            let io_ms = fields.nth(9)?.parse().ok()?;
            let weighted_ms = fields.next()?.parse().ok()?;
            Some((name.into(), Counters { io_ms, weighted_ms }))
        })
        .collect()
}

fn backing_devices(sysfs: &Path, fsid: &str, mount_source: &Path) -> HashSet<OsString> {
    let mut pending: Vec<_> = fs::read_dir(sysfs.join("fs/btrfs").join(fsid).join("devices"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    if let Ok(meta) = fs::metadata(mount_source)
        && meta.file_type().is_block_device()
    {
        pending.push(sysfs.join("dev/block").join(format!(
            "{}:{}",
            libc::major(meta.rdev()),
            libc::minor(meta.rdev()),
        )));
    }
    let mut devices = HashSet::new();
    while let Some(path) = pending.pop() {
        let Ok(path) = path.canonicalize() else {
            continue;
        };
        let Some(name) = path.file_name() else {
            continue;
        };
        if !devices.insert(name.to_owned()) {
            continue;
        }
        // A different partition on the same disk can keep the head busy.
        if path.join("partition").exists()
            && let Some(parent) = path.parent()
        {
            pending.push(parent.to_owned());
        }
        pending.extend(
            fs::read_dir(path.join("slaves"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path()),
        );
    }
    devices
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Load {
    Unknown,
    Light,
    Moderate,
    Busy,
}

fn load(previous: &DiskStats, current: &DiskStats, elapsed: Duration) -> Load {
    let mut level = Load::Unknown;
    let ms = elapsed.as_millis();
    for (device, now) in current {
        let Some(before) = previous.get(device) else {
            continue;
        };
        let Some(io) = now.io_ms.checked_sub(before.io_ms).map(u128::from) else {
            continue;
        };
        let Some(weighted) = now
            .weighted_ms
            .checked_sub(before.weighted_ms)
            .map(u128::from)
        else {
            continue;
        };
        if io * 100 >= ms * 75 || weighted >= ms {
            return Load::Busy;
        }
        if io * 100 >= ms * 30 || weighted * 100 >= ms * 50 {
            level = Load::Moderate;
        } else if level == Load::Unknown {
            level = Load::Light;
        }
    }
    level
}

impl Load {
    fn limits(self) -> (u64, u32) {
        match self {
            Load::Light => (8 * MIB, 50),
            Load::Moderate => (2 * MIB, 25),
            Load::Unknown | Load::Busy => (MIB, 10),
        }
    }
}

#[derive(Default)]
struct Sample {
    disks: DiskStats,
    read_bytes: Option<u64>,
}

struct Pacer<C> {
    clock: C,
    sample: Box<dyn FnMut() -> Sample>,
    previous: Sample,
    sampled_at: Duration,
    next_io: Duration,
    estimated_bytes: u64,
    load: Load,
}

fn bandwidth_delay(bytes: u64, rate: u64) -> Duration {
    Duration::from_nanos(
        (u128::from(bytes) * 1_000_000_000 / u128::from(rate)).min(u64::MAX.into()) as u64,
    )
}

impl<C: Clock> Pacer<C> {
    fn new(clock: C, mut sample: Box<dyn FnMut() -> Sample>) -> Self {
        let previous = sample();
        let now = clock.now();
        Self {
            clock,
            sample,
            previous,
            sampled_at: now,
            next_io: now + INTERVAL,
            estimated_bytes: 0,
            load: Load::Unknown,
        }
    }

    fn wait(&mut self, stop: &AtomicBool) -> io::Result<Duration> {
        loop {
            check_cancel(stop)?;
            let now = self.clock.now();
            let elapsed = now - self.sampled_at;
            if elapsed >= INTERVAL {
                let current = (self.sample)();
                self.load = load(&self.previous.disks, &current.disks, elapsed);
                if let (Some(before), Some(after)) = (self.previous.read_bytes, current.read_bytes)
                {
                    let attributed = after.saturating_sub(before);
                    if attributed > self.estimated_bytes {
                        let delay = bandwidth_delay(attributed, self.load.limits().0);
                        self.next_io = self.next_io.max(now + delay.saturating_sub(elapsed));
                    }
                }
                self.previous = current;
                self.sampled_at = now;
                self.estimated_bytes = 0;
            }
            if self.load != Load::Busy && now >= self.next_io {
                return Ok(now);
            }
            let wake = if self.load == Load::Busy {
                self.sampled_at + INTERVAL
            } else {
                self.next_io.min(self.sampled_at + INTERVAL)
            };
            self.clock.sleep((wake - now).min(YIELD_SLICE));
        }
    }

    fn charge(&mut self, began: Duration, bytes: u64) {
        let (rate, duty) = self.load.limits();
        let active = self.clock.now() - began;
        self.estimated_bytes = self.estimated_bytes.saturating_add(bytes);
        self.next_io = began + bandwidth_delay(bytes, rate).max(active.saturating_mul(100) / duty);
    }
}

pub(super) fn check_cancel(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Err(io::Error::other("duplicate analysis cancelled"));
    }
    Ok(())
}

pub(super) struct AnalysisIo {
    pacing: RefCell<Option<Pacer<SystemClock>>>,
    stop: &'static AtomicBool,
}

impl AnalysisIo {
    pub(super) fn new(
        low: bool,
        fsid: &str,
        mount_source: &Path,
        stop: &'static AtomicBool,
    ) -> Self {
        let pacing = low.then(|| {
            let devices = backing_devices(Path::new("/sys"), fsid, mount_source);
            Pacer::new(
                SystemClock::default(),
                Box::new(move || {
                    let disks = fs::read_to_string("/proc/diskstats")
                        .map_or_else(|_| DiskStats::new(), |text| diskstats(&text, &devices));
                    let read_bytes = fs::read_to_string("/proc/self/io").ok().and_then(|text| {
                        text.lines()
                            .find_map(|line| line.strip_prefix("read_bytes:")?.trim().parse().ok())
                    });
                    Sample { disks, read_bytes }
                }),
            )
        });
        Self {
            pacing: RefCell::new(pacing),
            stop,
        }
    }

    fn begin(&self) -> io::Result<Option<Duration>> {
        check_cancel(self.stop)?;
        self.pacing
            .borrow_mut()
            .as_mut()
            .map(|pacer| pacer.wait(self.stop))
            .transpose()
    }

    fn charge(&self, began: Option<Duration>, bytes: impl FnOnce() -> u64) {
        if let Some(began) = began
            && let Some(pacer) = self.pacing.borrow_mut().as_mut()
        {
            pacer.charge(began, bytes());
        }
    }

    pub(super) fn reader<R>(&self, reader: R) -> impl Read + '_
    where
        R: Read + 'static,
    {
        PacedReader { reader, io: self }
    }
}

struct PacedReader<'a, R> {
    reader: R,
    io: &'a AnalysisIo,
}

impl<R: Read> Read for PacedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Bound reads even if a caller uses a large Read::read_to_end buffer.
        let limit = buf.len().min(64 * 1024);
        let began = self.io.begin()?;
        let count = self.reader.read(&mut buf[..limit])?;
        self.io.charge(began, || count as u64);
        Ok(count)
    }
}

pub(super) struct AnalysisSource<'a, S> {
    pub(super) source: S,
    pub(super) io: &'a AnalysisIo,
    pub(super) nodesize: u32,
}

impl<S: MetadataSource> MetadataSource for AnalysisSource<'_, S> {
    fn search(&mut self, range: &SearchRange) -> Result<RawBatch<'_>, SourceError> {
        let began = self.io.begin()?;
        let result = self.source.search(range);
        self.io.charge(began, || {
            let bytes = result.as_ref().map_or(0, |batch| {
                used_bytes(batch.buf, batch.nr_items).unwrap_or(batch.buf.len()) as u64
            });
            // An empty or small result can still have required a leaf read.
            bytes.max(u64::from(self.nodesize))
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::FakeClock;

    fn sample(io_ms: u64, weighted_ms: u64) -> Sample {
        let devices = HashSet::from([OsString::from("sata1")]);
        let text = format!(
            "8 0 sata1 0 0 0 0 0 0 0 0 0 {io_ms} {weighted_ms}\n8 16 sata2 0 0 0 0 0 0 0 0 0 99999 99999"
        );
        Sample {
            disks: diskstats(&text, &devices),
            read_bytes: None,
        }
    }

    #[test]
    fn pacing_waits_under_load_and_resumes_from_diskstats_without_psi() {
        let clock = FakeClock::default();
        let mut samples = [sample(0, 0), sample(200, 240), sample(215, 255)].into_iter();
        let mut pacer = Pacer::new(
            clock.clone(),
            Box::new(move || samples.next().unwrap_or_default()),
        );
        let stop = AtomicBool::new(false);
        let began = pacer.wait(&stop).unwrap();
        assert_eq!(began, 2 * INTERVAL);
        assert_eq!(pacer.load, Load::Light);
        pacer.charge(began, MIB);
        assert_eq!(
            pacer.wait(&stop).unwrap() - began,
            Duration::from_millis(125)
        );
        assert!(
            clock
                .slept
                .borrow()
                .iter()
                .all(|slice| *slice <= YIELD_SLICE)
        );
    }

    #[test]
    fn pacing_uses_queue_depth_and_falls_back_to_a_cap_without_diskstats() {
        assert_eq!(
            load(&sample(0, 0).disks, &sample(10, 270).disks, INTERVAL),
            Load::Busy
        );
        assert_eq!(
            load(&sample(0, 0).disks, &sample(80, 90).disks, INTERVAL),
            Load::Moderate
        );
        let clock = FakeClock::default();
        let mut pacer = Pacer::new(clock.clone(), Box::new(Sample::default));
        let stop = AtomicBool::new(false);
        let began = pacer.wait(&stop).unwrap();
        pacer.charge(began, MIB);
        assert_eq!(pacer.wait(&stop).unwrap() - began, Duration::from_secs(1));
    }

    #[test]
    fn pacing_checks_cancellation_during_busy_waits() {
        use std::sync::Arc;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let clock = FakeClock::default();
        let mut called = 0;
        let mut pacer = Pacer::new(
            clock.clone(),
            Box::new(move || {
                called += 1;
                if called == 2 {
                    worker_stop.store(true, Ordering::Relaxed);
                }
                sample(called * 250, called * 250)
            }),
        );
        assert!(pacer.wait(&stop).is_err());
        assert!(clock.total_slept() <= INTERVAL + YIELD_SLICE);
    }
}
