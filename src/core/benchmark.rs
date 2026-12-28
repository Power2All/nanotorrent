// `nanotorrent --benchmark [--quick] [FOLDER]`: how fast this machine can do the
// two things a torrent client spends its time on.
//
// Every downloaded piece is hashed before it counts, and every byte is written
// to disk. Whichever of those is slower is the most this computer can download,
// however fast the connection - so that is the number the summary leads with.
// Hashing is measured with the engine's own SHA-1 (the same crate and backend
// librqbit verifies pieces with), on one core and on all of them, because the
// engine hashes pieces in parallel.
//
// ponytail: no random-read or seeding test. A file this run has just written
// is in the page cache, so random 16 KiB reads from it would measure memory,
// not the disk; doing it properly needs a file larger than RAM.

use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crate::bittorrent::torrent_create::{sha1, sha256};

use crate::core::configuration::Configuration;
use crate::core::environment::Environment;
use crate::ui::translator::Translator;

const MB: f64 = 1024.0 * 1024.0;

/// The size of one hashed piece: a common piece size, large enough that the
/// per-piece setup is noise.
const PIECE: usize = 1024 * 1024;

/// How long and how much each run measures.
#[derive(Clone, Copy)]
pub struct Plan {
    /// How long each hashing test runs for.
    pub hash_for: Duration,
    /// How much the disk test writes, and then reads back.
    pub disk_bytes: u64,
}

impl Plan {
    /// A couple of seconds, 64 MB written: an answer while you wait.
    pub const QUICK: Plan = Plan { hash_for: Duration::from_millis(400), disk_bytes: 64 << 20 };
    /// Ten seconds or so, a gigabyte written: past most disks' write caches.
    pub const FULL: Plan = Plan { hash_for: Duration::from_secs(2), disk_bytes: 1 << 30 };
}

/// What one run measured. Rates are in MB/s.
#[derive(Debug)]
pub struct Results {
    pub threads: usize,
    pub sha1_one: f64,
    pub sha1_all: f64,
    pub sha256_one: f64,
    /// Sequential write, including the flush to the device.
    pub write: f64,
    pub read: f64,
    /// Whether `read` may have come from memory rather than the disk: true
    /// wherever the file's cached pages could not be dropped first.
    pub read_cached: bool,
}

impl Results {
    /// The fastest download this machine could keep up with: the slower of
    /// verifying pieces and writing them.
    pub fn sustainable(&self) -> f64 {
        self.sha1_all.min(self.write)
    }
}

/// Run every test, with the disk tests in `dir`.
pub fn run(dir: &Path, plan: Plan) -> Result<Results> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let piece = noise(PIECE);

    let sha1_one = hash_rate(&piece, plan.hash_for, 1, sha1);
    let sha1_all = hash_rate(&piece, plan.hash_for, threads, sha1);
    // SHA-256 is what v2 torrents verify with. One core: it is the ratio to
    // SHA-1 that tells anyone anything.
    let sha256_one = hash_rate(&piece, plan.hash_for, 1, sha256);
    let (write, read, read_cached) = disk(dir, plan.disk_bytes)?;

    Ok(Results { threads, sha1_one, sha1_all, sha256_one, write, read, read_cached })
}

/// Bytes that do not compress, so a filesystem with transparent compression
/// (btrfs, ZFS, NTFS) writes what it is given. xorshift, because the quality
/// of the randomness does not matter and a dependency for it would.
fn noise(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// MB/s of whole pieces hashed, over `threads` threads for `time`.
fn hash_rate<T>(piece: &[u8], time: Duration, threads: usize, hash: fn(&[u8]) -> T) -> f64 {
    let start = Instant::now();
    let pieces: usize = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut n = 0;
                    while start.elapsed() < time {
                        std::hint::black_box(hash(piece));
                        n += 1;
                    }
                    n
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap_or(0)).sum()
    });
    pieces as f64 * piece.len() as f64 / MB / start.elapsed().as_secs_f64()
}

/// Write `bytes` to a scratch file in `dir` and flush it, then read it back.
/// The file is removed whatever happens.
fn disk(dir: &Path, bytes: u64) -> Result<(f64, f64, bool)> {
    let path = dir.join(format!("nanotorrent-benchmark-{}.tmp", std::process::id()));
    let block = noise(PIECE);

    let start = Instant::now();
    // A new file or nothing: the name is predictable, and in a shared /tmp a
    // link planted under it would have a gigabyte written wherever it points.
    // Cleaned up only once it is ours, so a name already taken is left alone.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| path.display().to_string())?;
    let _cleanup = Remove(path.clone());
    let mut written = 0u64;
    while written < bytes {
        file.write_all(&block)?;
        written += block.len() as u64;
    }
    // Into the device, not just the page cache: without this the "disk" speed
    // is the speed of memory, for as long as memory lasts.
    file.sync_all()?;
    let write = written as f64 / MB / start.elapsed().as_secs_f64();
    let cached = !drop_cache(&file);

    // Back through the same handle, not reopened by name.
    let start = Instant::now();
    file.seek(std::io::SeekFrom::Start(0))?;
    let read = std::io::copy(&mut std::io::BufReader::with_capacity(PIECE, file), &mut std::io::sink())?;
    Ok((write, read as f64 / MB / start.elapsed().as_secs_f64(), cached))
}

/// Ask the OS to forget the file's cached pages, so reading it back reads the
/// disk. Linux only; elsewhere the read is reported as possibly cached.
#[cfg(target_os = "linux")]
fn drop_cache(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: a valid open descriptor; the call only advises the kernel.
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) == 0 }
}

#[cfg(not(target_os = "linux"))]
fn drop_cache(_: &std::fs::File) -> bool {
    false
}

/// Removes the scratch file on the way out, error or not.
struct Remove(PathBuf);

impl Drop for Remove {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The lines `--help` shows for this.
pub fn usage(tr: &Translator) -> String {
    format!(
        "  nanotorrent --benchmark [--quick] [FOLDER]\n      {}\n\n{}\n",
        tr.i18n("cli_bench_flag"),
        tr.i18n("cli_bench_note"),
    )
}

/// The report, as printed.
pub fn report(r: &Results, dir: &Path, tr: &Translator) -> String {
    let rate = |mb: f64| format!("{mb:>8.0} MB/s");
    let mut out = format!("{}\n\n", tr.i18n1("cli_bench_title", &dir.display().to_string()));
    for (label, value) in [
        (tr.i18n("cli_bench_sha1_one"), rate(r.sha1_one)),
        (tr.i18n1("cli_bench_sha1_all", &r.threads.to_string()), rate(r.sha1_all)),
        (tr.i18n("cli_bench_sha256"), rate(r.sha256_one)),
        (tr.i18n("cli_bench_write"), rate(r.write)),
        (
            tr.i18n("cli_bench_read"),
            if r.read_cached {
                format!("{}  {}", rate(r.read), tr.i18n("cli_bench_read_cached"))
            } else {
                rate(r.read)
            },
        ),
    ] {
        out.push_str(&format!("  {value}  {label}\n"));
    }
    let best = r.sustainable();
    out.push_str(&format!(
        "\n{}\n{}\n",
        tr.i18n_args(
            "cli_bench_summary",
            &[&format!("{best:.0} MB/s"), &format!("{:.0} Mbit/s", best * 8.0 * MB / 1_000_000.0)]
        ),
        tr.i18n(if r.write < r.sha1_all { "cli_bench_disk_limits" } else { "cli_bench_cpu_limits" }),
    ));
    out
}

/// `--benchmark [--quick] [FOLDER]`. Returns `true` when it handled the
/// arguments.
pub fn handle(args: &[String]) -> Result<bool> {
    if args.first().map(String::as_str) != Some("--benchmark") {
        return Ok(false);
    }
    let rest = &args[1..];
    let plan = if rest.iter().any(|a| a == "--quick") { Plan::QUICK } else { Plan::FULL };
    let folder = rest.iter().find(|a| !a.starts_with("--")).map(PathBuf::from);

    // The configuration only for the language and the download folder. A
    // database that will not open - encrypted, say - is no reason not to
    // measure: English and the temp folder will do.
    let env = Environment::create();
    let cfg = crate::core::dbcli::open(&env).ok().map(Configuration::new);
    let tr = match &cfg {
        Some(cfg) => crate::load_translator(&env, cfg),
        None => Translator::load(&env.get_lang_path(), crate::DEFAULT_LOCALE),
    };
    let dir = folder
        .or_else(|| {
            cfg.as_ref()
                .and_then(|c| c.get_string("default_save_path"))
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
        })
        .unwrap_or_else(std::env::temp_dir);

    let needed = plan.disk_bytes + (64 << 20);
    if let Some((free, _)) = crate::core::utils::disk_space(&dir)
        && free < needed
    {
        anyhow::bail!(
            "{}",
            tr.i18n_args(
                "cli_bench_no_space",
                &[&dir.display().to_string(), &format!("{} MB", needed >> 20)]
            )
        );
    }

    println!("{}", tr.i18n("cli_bench_running"));
    let results = run(&dir, plan)?;
    print!("{}", report(&results, &dir, &tr));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A short run: every number comes back, and is a rate rather than a zero
    /// or a NaN from a division that went wrong. Leaves nothing behind.
    #[test]
    fn a_short_run_measures_everything() {
        let dir = std::env::temp_dir().join("nanotorrent-benchmark-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let r = run(&dir, Plan { hash_for: Duration::from_millis(50), disk_bytes: 4 << 20 }).unwrap();
        for (name, v) in [
            ("sha1_one", r.sha1_one),
            ("sha1_all", r.sha1_all),
            ("sha256_one", r.sha256_one),
            ("write", r.write),
            ("read", r.read),
        ] {
            assert!(v.is_finite() && v > 0.0, "{name} = {v}");
        }
        assert!(r.threads >= 1);
        assert_eq!(r.sustainable(), r.sha1_all.min(r.write));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the scratch file is removed");

        let tr = Translator::load(Path::new("no-such-lang-dir"), "en-US");
        let text = report(&r, &dir, &tr);
        assert!(text.contains("MB/s") && text.contains("Mbit/s"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The hash under test is the one the engine verifies with: a known
    /// digest, so a wrapper misconfigured into hashing nothing fails here
    /// rather than reporting an impressive number.
    #[test]
    fn the_engine_hash_is_really_sha1() {
        assert_eq!(
            sha1(b"abc"),
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
                0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d
            ]
        );
    }

    /// The full benchmark, as `--benchmark` runs it, against the temp folder.
    /// Ignored by default - it writes a gigabyte. Run it with
    /// `cargo test --release full_benchmark -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn full_benchmark() {
        let dir = std::env::temp_dir();
        let r = run(&dir, Plan::FULL).unwrap();
        let tr = Translator::load(Path::new("lang"), "en-US");
        println!("{}", report(&r, &dir, &tr));
        assert!(r.sustainable() > 0.0);
    }
}
