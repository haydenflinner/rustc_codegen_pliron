//! httparse: requests and responses with realistic header sets, parsed
//! from fixed buffers. `popular-httparse ITERS` prints `chk <c> ns <ns>`.
use std::hint::black_box;
use std::time::Instant;

const REQ: &[u8] = b"GET /wp-content/uploads/2010/03/hello-kitty-darth-vader-pink.jpg HTTP/1.1\r\n\
Host: www.kittyhell.com\r\n\
User-Agent: Mozilla/5.0 (Macintosh; U; Intel Mac OS X 10_6_3; ja-JP-mac; rv:1.9.2.3) Gecko/20100401 Firefox/3.6.3 Pathtraq/0.9\r\n\
Accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8\r\n\
Accept-Language: ja,en-us;q=0.7,en;q=0.3\r\n\
Accept-Encoding: gzip,deflate\r\n\
Accept-Charset: Shift_JIS,utf-8;q=0.7,*;q=0.7\r\n\
Keep-Alive: 115\r\n\
Connection: keep-alive\r\n\
Cookie: wp_ozh_wsa_visits=2; wp_ozh_wsa_visit_lasttime=xxxxxxxxxx; __utma=xxxxxxxxx.xxxxxxxxxx.xxxxxxxxxx.xxxxxxxxxx.xxxxxxxxxx.x; __utmz=xxxxxxxxx.xxxxxxxxxx.x.x.utmccn=(referral)|utmcsr=reader.livedoor.com|utmcct=/reader/|utmcmd=referral\r\n\r\n";

const RESP: &[u8] = b"HTTP/1.1 200 OK\r\n\
Date: Wed, 21 Oct 2015 07:28:00 GMT\r\n\
Server: Apache/2.4.1 (Unix)\r\n\
Last-Modified: Wed, 22 Jul 2009 19:15:56 GMT\r\n\
ETag: \"34aa387-d-1568eb00\"\r\n\
Accept-Ranges: bytes\r\n\
Content-Length: 51\r\n\
Vary: Accept-Encoding\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Cache-Control: max-age=3600, public\r\n\
X-Request-Id: f058ebd6-02f7-4d3f-942e-904344e8cde5\r\n\r\n";

const SMALL: &[u8] = b"POST /api/v1/items?id=42 HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n";

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let t0 = Instant::now();
    let mut chk = 0u64;
    for _ in 0..iters {
        for _ in 0..20_000 {
            let mut h = [httparse::EMPTY_HEADER; 32];
            let mut req = httparse::Request::new(&mut h);
            let n = match req.parse(black_box(REQ)).unwrap() {
                httparse::Status::Complete(n) => n,
                _ => 0,
            };
            chk = chk.wrapping_mul(31).wrapping_add(n as u64 + req.headers.len() as u64 + req.path.unwrap().len() as u64);
            let mut h = [httparse::EMPTY_HEADER; 32];
            let mut resp = httparse::Response::new(&mut h);
            let n = match resp.parse(black_box(RESP)).unwrap() {
                httparse::Status::Complete(n) => n,
                _ => 0,
            };
            let v: usize = resp.headers.iter().map(|h| h.value.len()).sum();
            chk = chk.wrapping_mul(31).wrapping_add(n as u64 + v as u64 + resp.code.unwrap() as u64);
            let mut h = [httparse::EMPTY_HEADER; 8];
            let mut req = httparse::Request::new(&mut h);
            let st = req.parse(black_box(SMALL)).unwrap();
            chk = chk.wrapping_add(st.is_complete() as u64 + req.method.unwrap().len() as u64);
        }
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
