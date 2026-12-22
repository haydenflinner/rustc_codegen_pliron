//! csv (BurntSushi): a fixed ~4 MiB CSV, generated in memory, read three
//! ways: raw byte records, string records, and serde deserialization into a
//! struct; then written back out. `popular-csv ITERS` prints `chk <c> ns <ns>`.
use std::hint::black_box;
use std::time::Instant;

#[derive(serde::Deserialize)]
struct Row {
    id: u64,
    name: String,
    city: String,
    lat: f64,
    lon: f64,
    pop: u32,
    note: String,
}

fn corpus() -> Vec<u8> {
    let names = ["Ada", "Grace", "Linus", "Ken", "Barbara", "Dennis", "Frances", "Edsger"];
    let cities = ["São Paulo", "Zürich", "New York, NY", "Kraków", "Austin", "Kyōto", "Lagos", "Oslo"];
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut out = b"id,name,city,lat,lon,pop,note\n".to_vec();
    let mut id = 0u64;
    while out.len() < 4 << 20 {
        id += 1;
        let r = next();
        let city = cities[(r >> 8) as usize % 8];
        let note = if r & 7 == 0 { "\"quoted, with \"\"escapes\"\"\"" } else { "plain note" };
        let line = format!(
            "{},{},{},{:.6},{:.6},{},{}\n",
            id,
            names[r as usize % 8],
            if city.contains(',') { format!("\"{city}\"") } else { city.to_string() },
            ((r >> 16) % 180_000) as f64 / 1000.0 - 90.0,
            ((r >> 32) % 360_000) as f64 / 1000.0 - 180.0,
            (r >> 40) % 10_000_000,
            note
        );
        out.extend_from_slice(line.as_bytes());
    }
    out
}

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let data = corpus();
    // One output buffer, touched once: a fresh 5 MiB buffer per iteration
    // page-faults in the kernel, and that work varies run to run.
    let mut out: Vec<u8> = vec![0; 6 << 20];
    let t0 = Instant::now();
    let mut chk = 0u64;
    for _ in 0..iters {
        let d = black_box(&data[..]);
        let mut rdr = csv::Reader::from_reader(d);
        let mut rec = csv::ByteRecord::new();
        let mut fields = 0u64;
        while rdr.read_byte_record(&mut rec).unwrap() {
            fields += rec.len() as u64 + rec.as_slice().len() as u64;
        }
        let mut rdr = csv::Reader::from_reader(d);
        let mut srec = csv::StringRecord::new();
        let mut chars = 0u64;
        while rdr.read_record(&mut srec).unwrap() {
            chars += srec.get(2).map_or(0, |s| s.chars().count() as u64);
        }
        let mut rdr = csv::Reader::from_reader(d);
        let mut acc = 0f64;
        out.clear();
        let mut wtr = csv::Writer::from_writer(&mut out);
        for row in rdr.deserialize::<Row>() {
            let r = row.unwrap();
            acc += r.lat * 0.5 + r.lon + r.pop as f64 + (r.id % 7) as f64 + r.name.len() as f64 + r.note.len() as f64;
            wtr.write_record([r.name.as_str(), r.city.as_str(), r.note.as_str()]).unwrap();
        }
        drop(wtr);
        chk = chk.wrapping_mul(1_000_003).wrapping_add(fields ^ chars ^ acc.to_bits() ^ out.len() as u64);
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
