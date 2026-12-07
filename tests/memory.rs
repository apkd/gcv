//! Linux/GNU time, release build: `GCV_BENCH_FILE=path cargo test --release
//! --test memory -- --ignored --nocapture`. The real print is optional.
//! Set GCV_BENCH_EXPECTED_STATS to the previous report (same input path) for
//! a byte-for-byte comparison, and RAYON_NUM_THREADS for comparable timings.
#![cfg(target_os = "linux")]

use serde::Deserialize;
use std::{
    env,
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

struct Bench {
    dir: tempfile::TempDir,
    samples: usize,
}

impl Bench {
    fn run(&self, label: &str, input: &Path, args: &[&str], export: bool) -> PathBuf {
        let output = self
            .dir
            .path()
            .join(if export { "frame.png" } else { "stats.json" });
        let rss_file = self.dir.path().join("rss.txt");
        let mut elapsed = Vec::new();
        let mut peak_kib = 0u64;
        for _ in 0..self.samples {
            let mut cmd = Command::new("time");
            cmd.args(["-f", "%M", "-o"])
                .arg(&rss_file)
                .arg(env!("CARGO_BIN_EXE_gcv"))
                .arg(input)
                .args(args);
            if export {
                cmd.arg("--export").arg(&output).stdout(Stdio::null());
            } else {
                cmd.arg("--stats").stdout(File::create(&output).unwrap());
            }
            let start = Instant::now();
            let result = cmd.output().expect("GNU time must be on PATH");
            elapsed.push(start.elapsed());
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            let kib: u64 = fs::read_to_string(&rss_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            peak_kib = peak_kib.max(kib);
        }
        elapsed.sort_unstable();
        eprintln!(
            "{label}: peak {:.1} MiB, median {:.3} s ({} runs)",
            peak_kib as f64 / 1024.,
            elapsed[elapsed.len() / 2].as_secs_f64(),
            self.samples
        );
        output
    }

    fn fixture(&self, name: &str, prefix: &str, block: &str, repeats: usize) -> PathBuf {
        let path = self.dir.path().join(name);
        let mut file = BufWriter::new(File::create(&path).unwrap());
        file.write_all(prefix.as_bytes()).unwrap();
        for _ in 0..repeats {
            file.write_all(block.as_bytes()).unwrap();
        }
        file.flush().unwrap();
        path
    }
}

#[derive(Deserialize)]
struct Totals {
    total_layers: usize,
    total_segments: usize,
}

fn totals(path: &Path) -> Totals {
    // Ignore the (potentially large) layers array, without allocating a Value.
    serde_json::from_reader(BufReader::new(File::open(path).unwrap())).unwrap()
}

#[test]
#[ignore = "release performance benchmark; set GCV_BENCH_FILE for the real print"]
fn large_file_memory_and_time() {
    let b = Bench {
        dir: tempfile::tempdir().unwrap(),
        samples: env::var("GCV_BENCH_SAMPLES")
            .ok()
            .map_or(3, |s| s.parse().unwrap()),
    };
    assert!(b.samples > 0);

    // Changing only the repetition count tests working memory versus chord
    // expansion without increasing Z-group count or generating a huge input.
    let prefix = "G0 X100\nM83\n";
    let circle = "G3 I-100 E1\n";
    let one = b.fixture("one.gcode", prefix, circle, 1);
    let one_report = totals(&b.run("single arc stats", &one, &[], false));
    let origin_move = gcv::parser::parse_gcode(prefix).unwrap().total_segments();
    let per_arc = one_report.total_segments - origin_move;
    let repeats = 31_826;
    let arcs = b.fixture("circles.gcode", prefix, circle, repeats);
    let expanded = totals(&b.run("100M-chord stats", &arcs, &[], false));
    assert_eq!(expanded.total_layers, one_report.total_layers);
    assert_eq!(expanded.total_segments, origin_move + repeats * per_arc);

    let straight = b.fixture("straight.gcode", "M83\n", "G1 X1 E1\nG1 X0 E1\n", 500_000);
    b.run("1M straight moves stats", &straight, &[], false);
    if let Some(file) = env::var_os("GCV_BENCH_FILE") {
        let path = Path::new(&file);
        let report = b.run("real stats", path, &[], false);
        let n = totals(&report).total_layers;
        if let Some(expected) = env::var_os("GCV_BENCH_EXPECTED_STATS") {
            assert!(
                Command::new("cmp")
                    .arg(expected)
                    .arg(&report)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        b.run("real feature PNG", path, &[], true);
        b.run("real scalar PNG", path, &["--color-mode", "speed"], true);
        if n != 0 {
            let first = (n - 1).min(30_000);
            let last = (n - 1).min(first + 50);
            b.run(
                "real selected flow PNG",
                path,
                &[
                    "--color-mode",
                    "flow",
                    "--show-travel",
                    "--min-layer",
                    &first.to_string(),
                    "--layer",
                    &last.to_string(),
                ],
                true,
            );
        }
    }
}
