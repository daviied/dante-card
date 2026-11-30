//! Debug recorder: while `/run/dante-card/tap` lists a tap name (one per line, for example
//! "Spotify in", "Mixer out", "BT-ULT-WEAR out"), the audio at that point is written raw
//! (S32 LE, interleaved) to `/var/tmp/dante-card-tap-<name>.raw`, at most [`MAX_SECONDS`].

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::RwLock;
use std::time::Duration;

const FLAG: &str = "/run/dante-card/tap";
const MAX_SECONDS: usize = 30;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static TAPS: RwLock<Vec<(String, Sender<Vec<i32>>)>> = RwLock::new(Vec::new());

/// Watches the flag file (twice a second).
pub fn start() {
    let _ = std::thread::Builder::new().name("tap".into()).spawn(|| loop {
        let want: Vec<String> = std::fs::read_to_string(FLAG)
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let same = {
            let taps = TAPS.read().unwrap();
            taps.len() == want.len() && taps.iter().all(|(n, _)| want.contains(n))
        };
        if !same {
            // Write-locked only on a change, so the audio threads' `try_read` does not fail.
            let mut taps = TAPS.write().unwrap();
            taps.retain(|(n, _)| want.contains(n));
            for name in &want {
                if !taps.iter().any(|(n, _)| n == name) {
                    taps.push((name.clone(), writer(name)));
                }
            }
            ACTIVE.store(!taps.is_empty(), Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(500));
    });
}

fn writer(name: &str) -> Sender<Vec<i32>> {
    let (tx, rx) = channel::<Vec<i32>>();
    let file: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let path = format!("/var/tmp/dante-card-tap-{file}.raw");
    std::thread::spawn(move || {
        let Ok(f) = std::fs::File::create(&path) else { return };
        let mut f = std::io::BufWriter::new(f);
        let mut bytes = 0usize;
        for buf in rx {
            // Frames are not known here: limit by bytes at 8 channels, 48 kHz.
            if bytes > MAX_SECONDS * 48_000 * 8 * 4 {
                continue;
            }
            for s in &buf {
                let _ = f.write_all(&s.to_le_bytes());
            }
            bytes += buf.len() * 4;
        }
        let _ = f.flush();
    });
    tx
}

/// Records `samples` if a tap named `name` is on. Cheap when no tap is on.
pub fn note(name: &str, samples: &[i32]) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(taps) = TAPS.try_read() {
        if let Some((_, tx)) = taps.iter().find(|(n, _)| n == name) {
            let _ = tx.send(samples.to_vec());
        }
    }
}
