//! Read-only census of the real ~/.gemini/tmp store:
//! `cargo run -p rhand-gemini --example real_store_census`.
use rhand_core::*;
use rhand_gemini::GeminiSessions;

fn main() {
    let r = GeminiSessions::new(GeminiSessions::default_root().expect("no home dir"));
    let all = r.list(&SessionFilter::default()).expect("list");
    let mut tot = ReadStats::default();
    let (mut jsonl, mut with_cwd) = (0, 0);
    for s in &all {
        if s.path.extension().is_some_and(|e| e == "jsonl") {
            jsonl += 1;
        }
        if s.cwd.is_some() {
            with_cwd += 1;
        }
        let t = r.read(s).expect("read");
        tot.lines += t.stats.lines;
        tot.parsed += t.stats.parsed;
        tot.unknown += t.stats.unknown;
        tot.malformed += t.stats.malformed;
    }
    println!(
        "sessions={} jsonl={} with_cwd={} stats={:?}",
        all.len(),
        jsonl,
        with_cwd,
        tot
    );
}
