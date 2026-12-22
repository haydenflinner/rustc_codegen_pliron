//! Identical-constant merging (`PLIRON_WASM_DATAMERGE=1`): two objects
//! each carry a copy of one panic location (a file-name string and a
//! `Location` pointing at it). The copies share an address once merged,
//! the `Location`s included (their relocation targets merged first);
//! a static with the same bytes and a constant of another alignment keep
//! their own. The objects are written by hand in the `pliron.link` format.
// r[verify wasm.ld.datamerge]

use wasm_encoder as we;
use wasmparser as wp;

const MERGEABLE: u8 = 16;
const USED: u8 = 8;
const FILE: &[u8] = b"src/lib.rs";

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend((s.len() as u32).to_le_bytes());
    out.extend(s.as_bytes());
}

/// `(name, flags, align, bytes, relocations (offset, target))`.
type D<'a> = (&'a str, u8, u32, Vec<u8>, Vec<(u32, &'a str)>);

fn object(data: &[D]) -> Vec<u8> {
    let mut link = Vec::new();
    link.extend(0u32.to_le_bytes()); // no functions
    link.extend((data.len() as u32).to_le_bytes());
    for (name, flags, align, bytes, relocs) in data {
        put_str(&mut link, name);
        link.push(*flags);
        link.extend(align.to_le_bytes());
        link.extend((bytes.len() as u32).to_le_bytes());
        link.extend(bytes);
        link.extend((relocs.len() as u32).to_le_bytes());
        for (off, sym) in relocs {
            link.extend(off.to_le_bytes());
            link.push(0); // data
            put_str(&mut link, sym);
            link.extend(0u32.to_le_bytes());
        }
    }
    let mut m = we::Module::new();
    m.section(&we::CustomSection {
        name: "pliron.link".into(),
        data: link.into(),
    });
    m.finish()
}

/// A root (`#[used]`, so the link keeps it) `[marker, pointer to target]`.
fn root<'a>(name: &'a str, marker: u32, target: &'a str) -> D<'a> {
    let mut b = marker.to_le_bytes().to_vec();
    b.extend([0; 4]);
    (name, USED, 4, b, vec![(4, target)])
}

/// One object's copy of the location, plus `extra`.
fn unit<'a>(marker: u32, extra: Vec<D<'a>>) -> Vec<u8> {
    let mut loc = vec![0u8; 4];
    loc.extend((FILE.len() as u32).to_le_bytes());
    loc.extend(42u32.to_le_bytes());
    let mut d = vec![
        ("__rcg_alloc.1", MERGEABLE, 1, FILE.to_vec(), vec![]),
        ("__rcg_alloc.2", MERGEABLE, 4, loc, vec![(0, "__rcg_alloc.1")]),
        root("root", marker, "__rcg_alloc.2"),
    ];
    d.extend(extra);
    object(&d)
}

/// The linked module's initial memory.
fn link(test: &str, objects: &[Vec<u8>]) -> Vec<u8> {
    let dir = std::env::temp_dir().join(format!("pliron-wasm-ld-{test}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut argv = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        let p = dir.join(format!("{i}.o"));
        std::fs::write(&p, o).unwrap();
        argv.push(p.to_str().unwrap().to_string());
    }
    let out = dir.join("out.wasm");
    argv.extend(["--no-entry".to_string(), "-o".to_string(), out.to_str().unwrap().to_string()]);
    pliron_wasm_ld::link(argv).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    wp::Validator::new().validate_all(&bytes).unwrap();
    let mut mem = Vec::new();
    for p in wp::Parser::new(0).parse_all(&bytes) {
        if let wp::Payload::DataSection(r) = p.unwrap() {
            for d in r {
                let d = d.unwrap();
                let wp::DataKind::Active { offset_expr, .. } = d.kind else {
                    panic!("passive segment")
                };
                let Ok(wp::Operator::I32Const { value }) =
                    offset_expr.get_operators_reader().read()
                else {
                    panic!("segment offset")
                };
                let at = value as usize;
                if mem.len() < at + d.data.len() {
                    mem.resize(at + d.data.len(), 0);
                }
                mem[at..at + d.data.len()].copy_from_slice(d.data);
            }
        }
    }
    mem
}

fn word(mem: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(mem[at..at + 4].try_into().unwrap())
}

/// The pointer stored after `marker`.
fn target(mem: &[u8], marker: u32) -> u32 {
    let m = marker.to_le_bytes();
    let at = mem.windows(4).position(|w| w == m).expect("marker");
    word(mem, at + 4)
}

fn count(mem: &[u8], pat: &[u8]) -> usize {
    mem.windows(pat.len()).filter(|w| *w == pat).count()
}

fn objects() -> Vec<Vec<u8>> {
    vec![
        unit(0xA1A1_A1A1, vec![]),
        unit(
            0xB2B2_B2B2,
            vec![
                // A static: its address is its own.
                ("FILE_STATIC", 0, 1, FILE.to_vec(), vec![]),
                root("root_s", 0xC3C3_C3C3, "FILE_STATIC"),
                // A constant of another alignment.
                ("__rcg_alloc.3", MERGEABLE, 2, FILE.to_vec(), vec![]),
                root("root_a", 0xD4D4_D4D4, "__rcg_alloc.3"),
            ],
        ),
    ]
}

#[test]
fn identical_constants_share_one_address() {
    // SAFETY: this test binary has one test; nothing else reads the
    // environment concurrently.
    unsafe { std::env::remove_var("PLIRON_WASM_DATAMERGE") };
    let off = link("dm-off", &objects());
    unsafe { std::env::set_var("PLIRON_WASM_DATAMERGE", "1") };
    let on = link("dm-on", &objects());
    unsafe { std::env::remove_var("PLIRON_WASM_DATAMERGE") };

    // Off: every copy is its own.
    assert_eq!(count(&off, FILE), 4);
    assert_ne!(target(&off, 0xA1A1_A1A1), target(&off, 0xB2B2_B2B2));

    // On: one location, pointing at one string; the static and the
    // 2-aligned constant stay.
    assert_eq!(count(&on, FILE), 3);
    let loc = target(&on, 0xA1A1_A1A1);
    assert_eq!(loc, target(&on, 0xB2B2_B2B2));
    let file = word(&on, loc as usize);
    assert_eq!(&on[file as usize..file as usize + FILE.len()], FILE);
    assert_eq!(word(&on, loc as usize + 4), FILE.len() as u32);
    assert_eq!(word(&on, loc as usize + 8), 42);
    assert_ne!(target(&on, 0xC3C3_C3C3), file);
    assert_ne!(target(&on, 0xD4D4_D4D4), file);
    assert_ne!(target(&on, 0xC3C3_C3C3), target(&on, 0xD4D4_D4D4));
    assert!(on.len() < off.len());
}
