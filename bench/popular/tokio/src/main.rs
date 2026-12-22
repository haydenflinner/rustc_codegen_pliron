//! tokio scheduler and channels on a current-thread runtime: an mpsc
//! ping-pong between two tasks, a fan-out of short tasks joined through a
//! JoinSet, oneshot hand-offs and a contended async Mutex.
//! `popular-tokio ITERS` prints `chk <checksum> ns <ns>`.
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::{yield_now, JoinSet};

async fn ping_pong(n: u64) -> u64 {
    let (tx_a, mut rx_a) = mpsc::channel::<u64>(1);
    let (tx_b, mut rx_b) = mpsc::channel::<u64>(1);
    let echo = tokio::spawn(async move {
        let mut s = 0u64;
        while let Some(v) = rx_a.recv().await {
            s = s.wrapping_add(v);
            if tx_b.send(v.wrapping_mul(3) ^ 1).await.is_err() {
                break;
            }
        }
        s
    });
    let mut acc = 0u64;
    for i in 0..n {
        tx_a.send(i ^ acc).await.unwrap();
        acc = acc.wrapping_add(rx_b.recv().await.unwrap());
    }
    drop(tx_a);
    acc ^ echo.await.unwrap()
}

async fn fan_out(n: u64) -> u64 {
    let mut set = JoinSet::new();
    for i in 0..n {
        set.spawn(async move {
            let mut v = i;
            for _ in 0..3 {
                yield_now().await;
                v = v.wrapping_mul(0x9e37_79b9).rotate_left(7);
            }
            v
        });
    }
    let mut s = 0u64;
    while let Some(r) = set.join_next().await {
        s ^= r.unwrap();
    }
    s
}

async fn oneshots(n: u64) -> u64 {
    let mut s = 0u64;
    for i in 0..n {
        let (tx, rx) = oneshot::channel();
        let h = tokio::spawn(async move { tx.send(i * 7).unwrap() });
        s = s.wrapping_add(rx.await.unwrap());
        h.await.unwrap();
    }
    s
}

async fn mutex(tasks: u64, rounds: u64) -> u64 {
    let m = Arc::new(Mutex::new(0u64));
    let mut set = JoinSet::new();
    for t in 0..tasks {
        let m = m.clone();
        set.spawn(async move {
            for r in 0..rounds {
                let mut g = m.lock().await;
                *g = g.wrapping_mul(31).wrapping_add(t ^ r);
                drop(g);
                yield_now().await;
            }
        });
    }
    while let Some(r) = set.join_next().await {
        r.unwrap();
    }
    let v = *m.lock().await;
    v
}

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(4);
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let t0 = Instant::now();
    let chk = rt.block_on(async {
        let mut chk = 0u64;
        for _ in 0..iters {
            let a = ping_pong(black_box(50_000)).await;
            let b = fan_out(black_box(20_000)).await;
            let c = oneshots(black_box(20_000)).await;
            let d = mutex(black_box(64), black_box(200)).await;
            chk = chk.wrapping_mul(1_000_003).wrapping_add(a ^ b.rotate_left(9) ^ c.rotate_left(19) ^ d);
        }
        chk
    });
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
