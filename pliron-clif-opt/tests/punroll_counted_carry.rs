//! `PLIRON_PUNROLL_COUNTED_CARRY=1`: `punroll` unrolls a counted loop of
//! unknown length when a header parameter is updated on the latch backedge
//! by `iadd(p, uextend(icmp ...))` or `select(icmp ..., p + 1, p)` (e.g.
//! `rayon::slice::sort`'s `branchless_partition` loops), while leaving
//! plain counted loops without a carry step rolled.

use cranelift_codegen::ir::Function;

const CARRY_CLIF: &str = r#"
function %branchless_part(i64, i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i32):
    v4 = iconst.i64 0
    jump block1(v4, v0, v1)

block1(v10: i64, v11: i64, v12: i64):
    v13 = ireduce.i8 v10
    store notrap v13, v11
    v14 = load.i32 notrap v12
    v15 = iconst.i64 1
    v16 = iadd v10, v15
    v17 = icmp ugt v2, v16
    v18 = icmp uge v14, v3
    v19 = uextend.i64 v18
    v20 = iadd v19, v11
    v21 = iconst.i64 4
    v22 = iadd v12, v21
    brif v17, block1(v16, v20, v22), block2(v20)

block2(v30: i64):
    return v30
}
"#;

const SELECT_CARRY_CLIF: &str = r#"
function %select_part(i64, i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i32):
    v4 = iconst.i64 0
    jump block1(v4, v0, v1)

block1(v10: i64, v11: i64, v12: i64):
    v13 = ireduce.i8 v10
    store notrap v13, v11
    v14 = load.i32 notrap v12
    v15 = iconst.i64 1
    v16 = iadd v10, v15
    v17 = icmp ugt v2, v16
    v18 = icmp ult v14, v3
    v19 = iadd v11, v15
    v20 = select v18, v19, v11
    v21 = iconst.i64 4
    v22 = iadd v12, v21
    brif v17, block1(v16, v20, v22), block2(v20)

block2(v30: i64):
    return v30
}
"#;

const PLAIN_CLIF: &str = r#"
function %plain_copy(i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3, v0, v1)

block1(v10: i64, v11: i64, v12: i64):
    v13 = load.i32 notrap v12
    store notrap v13, v11
    v14 = iconst.i64 1
    v15 = iadd v10, v14
    v16 = icmp ugt v2, v15
    v17 = iconst.i64 4
    v18 = iadd v11, v17
    v19 = iadd v12, v17
    brif v16, block1(v15, v18, v19), block2

block2:
    return
}
"#;

fn run_punroll(clif: &str) -> (Function, usize) {
    let before: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut f = before.clone();
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let prof = rustc_hash::FxHashMap::default();
    let n = pliron_clif_opt::punroll::run(&mut f, &mut an, "test", &prof, false);
    if n > 0 {
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(&f, &flags)
            .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
        pliron_clif_opt::diffcheck::check(
            &before,
            &f,
            &pliron_clif_opt::diffcheck::Facts::default(),
            &pliron_clif_opt::diffcheck::Config::default(),
        )
        .unwrap_or_else(|m| panic!("{m}\n{}", f.display()));
    }
    (f, n)
}

#[test]
fn punroll_counted_carry_bidirectional() {
    if let Ok(mode) = std::env::var("PUNROLL_CARRY_CHILD") {
        let on = mode == "1";
        let (_, n_carry) = run_punroll(CARRY_CLIF);
        let (_, n_sel) = run_punroll(SELECT_CARRY_CLIF);
        let (_, n_plain) = run_punroll(PLAIN_CLIF);
        if on {
            assert_eq!(n_carry, 1, "expected carry loop to unroll");
            assert_eq!(n_sel, 1, "expected select-carry loop to unroll");
        } else {
            assert_eq!(n_carry, 0, "expected carry loop rolled when off");
            assert_eq!(n_sel, 0, "expected select-carry loop rolled when off");
        }
        // Negative: plain counted loop without carry step must stay rolled either way.
        assert_eq!(n_plain, 0, "plain loop must stay rolled");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for mode in ["0", "1"] {
        let out = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("punroll_counted_carry_bidirectional")
            .env("PUNROLL_CARRY_CHILD", mode)
            .env("PLIRON_PUNROLL_COUNTED_CARRY", mode)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mode={mode} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
