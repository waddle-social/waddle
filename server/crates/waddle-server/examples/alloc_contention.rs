//! Allocator contention load test: parse stanzas on one Tokio worker and drop
//! them on another, the way sessions and the router hand stanzas around.
//!
//! ```sh
//! cargo run --release -p waddle-server --example alloc_contention
//! cargo run --release -p waddle-server --example alloc_contention --features bench-jemalloc
//! ```
//!
//! Prints one line: allocator, throughput, parse p50/p99 and peak RSS.

use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use xmpp_parsers::message::Message;

#[cfg(feature = "bench-jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const PRODUCERS: usize = 32;
const CONSUMERS: usize = 32;
const PER_PRODUCER: usize = 20_000;

fn stanza(i: usize) -> String {
    format!(
        "<message xmlns='jabber:client' type='groupchat' id='m{i}' \
         from='room@muc.example.org/nick{p}' to='user{p}@example.org/res'>\
         <body>message number {i}: the quick brown fox jumps over the lazy dog, \
         repeatedly, so the body is a realistic chat length</body>\
         <markable xmlns='urn:xmpp:chat-markers:0'/>\
         <origin-id xmlns='urn:xmpp:sid:0' id='o{i}'/>\
         <stanza-id xmlns='urn:xmpp:sid:0' id='s{i}' by='room@muc.example.org'/>\
         <reply xmlns='urn:xmpp:reply:0' to='a@b/c' id='x'/>\
         <reactions xmlns='urn:xmpp:reactions:0' id='y'><reaction>a</reaction></reactions>\
         </message>",
        p = i % 97
    )
}

fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .unwrap();
    let name = if cfg!(feature = "bench-jemalloc") {
        "jemalloc"
    } else {
        "system"
    };
    let (mut latencies, elapsed) = rt.block_on(async {
        let mut txs = Vec::new();
        let mut consumers = Vec::new();
        for _ in 0..CONSUMERS {
            let (tx, mut rx) = mpsc::channel::<(minidom::Element, Message)>(256);
            txs.push(tx);
            consumers.push(tokio::spawn(async move {
                while let Some(item) = rx.recv().await {
                    drop(item); // freed on a different task/thread than it was built on
                }
            }));
        }
        let start = Instant::now();
        let mut producers = Vec::new();
        for p in 0..PRODUCERS {
            let tx = txs[p % CONSUMERS].clone();
            producers.push(tokio::spawn(async move {
                let mut lat = Vec::with_capacity(PER_PRODUCER);
                for i in 0..PER_PRODUCER {
                    let raw = stanza(i);
                    let t = Instant::now();
                    let el: minidom::Element = raw.parse().unwrap();
                    let msg = Message::try_from(el.clone()).unwrap();
                    lat.push(t.elapsed());
                    tx.send((el, msg)).await.unwrap();
                }
                lat
            }));
        }
        drop(txs);
        let mut all: Vec<Duration> = Vec::new();
        for p in producers {
            all.extend(p.await.unwrap());
        }
        for c in consumers {
            c.await.unwrap();
        }
        (all, start.elapsed())
    });
    latencies.sort_unstable();
    let q = |f: f64| latencies[((latencies.len() as f64 * f) as usize).min(latencies.len() - 1)];
    println!(
        "allocator={name} workers={workers} msgs={} msgs/s={:.0} parse_p50={:?} parse_p99={:?} peak_rss_mib={:.1}",
        latencies.len(),
        latencies.len() as f64 / elapsed.as_secs_f64(),
        q(0.50),
        q(0.99),
        peak_rss_kib() as f64 / 1024.0
    );
}
