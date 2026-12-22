//! ripgrep's engine (grep-searcher + grep-regex) over a fixed in-memory
//! corpus: `popular-ripgrep ITERS` prints `chk <checksum> ns <timed ns>`.
//! The corpus is generated from a fixed seed; `bench/popular/run.py`
//! subtracts the ITERS run from the 2*ITERS run, so setup is not counted.
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::sinks::UTF8;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use std::hint::black_box;
use std::time::Instant;

const WORDS: &[&str] = &[
    "the", "of", "and", "to", "in", "is", "was", "that", "for", "it", "with", "as", "his",
    "on", "be", "at", "by", "had", "not", "are", "but", "from", "or", "have", "an", "they",
    "which", "one", "you", "were", "her", "all", "she", "there", "would", "their", "we",
    "him", "been", "has", "when", "who", "will", "more", "no", "if", "out", "so", "said",
    "what", "up", "its", "about", "into", "than", "them", "can", "only", "other", "new",
    "some", "could", "time", "these", "two", "may", "then", "do", "first", "any", "my",
    "now", "such", "like", "our", "over", "man", "me", "even", "most", "made", "after",
    "also", "did", "many", "before", "must", "through", "back", "years", "where", "much",
    "your", "way", "well", "down", "should", "because", "each", "just", "those", "people",
    "Holmes", "Watson", "London", "Baker", "Street", "morning", "evening", "running",
    "searching", "matching", "compiling", "error", "warning", "fatal", "struct", "impl",
    "function", "return", "value", "buffer", "pointer", "register", "café", "naïve",
    "über", "Ångström", "résumé", "0x7fff", "2026", "1887", "42", "3.14159", "fn()",
    "self.next()", "Vec<u8>", "&mut", "->", "#[inline]", "(", ")", ",", ".", ";",
];

fn corpus(bytes: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut out = Vec::with_capacity(bytes + 256);
    while out.len() < bytes {
        let n = 4 + (next() % 14) as usize;
        for i in 0..n {
            if i > 0 {
                out.push(b' ');
            }
            out.extend_from_slice(WORDS[(next() % WORDS.len() as u64) as usize].as_bytes());
        }
        out.push(b'\n');
    }
    out
}

fn count(searcher: &mut grep_searcher::Searcher, m: &RegexMatcher, hay: &[u8]) -> u64 {
    let mut acc = 0u64;
    searcher
        .search_slice(
            m,
            hay,
            UTF8(|lnum, line| {
                acc = acc.wrapping_mul(31).wrapping_add(lnum ^ line.len() as u64);
                Ok(true)
            }),
        )
        .unwrap();
    acc
}

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let hay = corpus(2 << 20);
    // The searches `rg` runs for typical queries: a rare literal, a
    // case-insensitive word, an alternation with word boundaries, a Unicode
    // word-class suffix, and a capitalized word followed by a number.
    let pats: &[(&str, bool)] = &[
        ("Holmes", false),
        ("watson", true),
        (r"\b(error|warning|fatal)\b", false),
        (r"\w+ing\b", false),
        (r"[A-Z][a-z]+ [0-9]{2,4}", false),
    ];
    let ms: Vec<RegexMatcher> = pats
        .iter()
        .map(|&(p, ci)| RegexMatcherBuilder::new().case_insensitive(ci).build(p).unwrap())
        .collect();
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(b'\x00'))
        .build();
    let t0 = Instant::now();
    let mut chk = 0u64;
    for _ in 0..iters {
        for m in &ms {
            chk = chk.wrapping_mul(1_000_003).wrapping_add(count(&mut searcher, m, black_box(&hay)));
        }
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
