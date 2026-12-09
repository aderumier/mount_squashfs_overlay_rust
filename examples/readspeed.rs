//! Library-level read throughput: `cargo run --release --example readspeed <image> <path>...`
use squashoverlay::layer::SquashLayer;
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let layer = SquashLayer::open(&a[0]).unwrap();
    for p in &a[1..] {
        for bs in [128 * 1024usize, 1 << 20] {
            let r = layer.open_file(p).unwrap();
            let mut buf = vec![0u8; bs];
            let t = Instant::now();
            let mut off = 0u64;
            loop {
                let n = r.read_at(&mut buf, off).unwrap();
                if n == 0 { break; }
                off += n as u64;
            }
            println!("{p} read_at bs={:>4}K: {:.0} MB/s", bs / 1024, off as f64 / 1048576.0 / t.elapsed().as_secs_f64());
        }
        let t = Instant::now();
        let n = layer.copy_to(p, &mut std::io::sink()).unwrap();
        println!("{p} copy_to: {:.0} MB/s", n as f64 / 1048576.0 / t.elapsed().as_secs_f64());
    }
}
