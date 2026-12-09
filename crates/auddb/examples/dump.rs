// 手工排查用：把一条文件按 DdbSource 解一遍，打印前若干样本和总数。
fn main() {
    let path = std::env::args().nth(1).expect("用法: dump <文件> [秒数]");
    let mut src = auddb::DdbSource::open(&path).expect("打不开");
    use rodio::Source as _;
    println!(
        "channels={} rate={} dur={:?}",
        src.channels(),
        src.sample_rate(),
        src.total_duration()
    );
    let mut n = 0usize;
    let mut nz = 0usize;
    for s in &mut src {
        if n < 8 { print!("{s} "); }
        if s != 0 { nz += 1; }
        n += 1;
    }
    println!("\ntotal={n} nonzero={nz}");
}
