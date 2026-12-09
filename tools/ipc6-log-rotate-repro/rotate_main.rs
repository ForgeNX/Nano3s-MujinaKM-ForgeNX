// Host driver for the real module: rotate PATH once, print the outcome.
// usage: rotate_main PATH ROTATE_AT KEEP
#[path = "../../mujina-miner/src/board/nano3s_log_rotate.rs"]
#[allow(dead_code)]
mod lr;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let path = std::path::Path::new(&a[1]);
    let at: u64 = a[2].parse().unwrap();
    let keep: u64 = a[3].parse().unwrap();
    match lr::rotate_if_needed(path, at, keep) {
        Ok(Some(r)) => println!("rotated: previous={} kept={}", r.previous_bytes, r.kept_bytes),
        Ok(None) => println!("nothing to do"),
        Err(e) => {
            println!("rotate error: {e}");
            std::process::exit(1);
        }
    }
}
