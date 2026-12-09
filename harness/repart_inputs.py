#!/usr/bin/env python3
"""Measure PLIRON_REPART on ctime.py's direct-rustc inputs (kernels/syn).

Cargo cannot build the registry syn source because its unpackaged
syn-test-suite dev-dependency still participates in resolution. ctime.py
already owns the direct-rustc dependency setup; this harness reuses it and
keeps the same keyed-backend/log/object measurement shape as repart_size.py.
"""
import argparse, collections, os, subprocess, sys
sys.path.insert(0, os.path.dirname(__file__))
import backend_path, ctime, repart_size

def build_input(name, args, mode, target_dir, units, extra_env):
    env = os.environ.copy()
    for k in list(env):
        if k.startswith('PLIRON_'):
            del env[k]
    env.update(extra_env)
    env['PLIRON_STATS'] = '1'
    env['PLIRON_REPART_DUMP'] = 'items'
    env['RUSTUP_TOOLCHAIN'] = ctime.TOOLCHAIN
    env['RUSTC_ICE'] = os.path.join(ctime.ROOT, 'target/ices')
    if mode == 'off':
        env['PLIRON_REPART'] = '0'
    else:
        env['PLIRON_REPART'] = {'identity': 'identity', 'on': '1'}.get(mode, mode)
    be = backend_path.backend_path(env=env)
    os.makedirs(target_dir, exist_ok=True)
    log = target_dir + '-build.log'
    cmd = [ctime.RUSTC, '-O', '--out-dir', target_dir] + args + [
        f'-Zcodegen-backend={be}', '-C', f'codegen-units={units}']
    with open(log, 'w') as f:
        r = subprocess.run(cmd, env=env, stdout=subprocess.DEVNULL, stderr=f)
    if r.returncode:
        sys.exit(f'repart_inputs.py: rustc failed for {name}/{mode}; see {log}')
    return log

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--input', required=True, help='ctime input name, e.g. kernels or syn')
    ap.add_argument('--modes', default='identity,on')
    ap.add_argument('--codegen-units', type=int, default=8)
    ap.add_argument('--prefix', required=True)
    ap.add_argument('--env', action='append', default=[])
    a = ap.parse_args()
    mode_env = {}
    for e in a.env:
        mode, kv = e.split(':', 1); k, v = kv.split('=', 1)
        mode_env.setdefault(mode, {})[k] = v
    inputs = ctime.inputs()
    if a.input not in inputs:
        sys.exit(f'repart_inputs.py: no ctime input {a.input}; have {sorted(inputs)}')
    ar = repart_size.llvm_tool('llvm-ar')
    objdump = repart_size.llvm_tool('llvm-objdump')
    nm = repart_size.llvm_tool('llvm-nm')
    rows = {}
    for mode in a.modes.split(','):
        td = os.path.abspath(f'{a.prefix}-{mode}')
        log = build_input(a.input, inputs[a.input], mode, td, a.codegen_units, mode_env.get(mode, {}))
        cname = a.input.replace('-', '_')
        if '--crate-name' in inputs[a.input]:
            cname = inputs[a.input][inputs[a.input].index('--crate-name') + 1]
        elif inputs[a.input] and inputs[a.input][0].endswith('.rs'):
            cname = os.path.splitext(os.path.basename(inputs[a.input][0]))[0]
        rlib = os.path.join(td, f'lib{cname}.rlib')
        row = repart_size.measure(rlib, ar, objdump, nm)
        row['target_dir'] = td; row['log'] = log; row['plan'] = repart_size.parse_plan(log)
        rows[mode] = row
    base = rows.get('identity') or rows.get('off')
    for mode, row in rows.items():
        delta = ''
        if base and mode not in ('identity', 'off'):
            d = row['text'] - base['text']
            delta = f' vs identity {d:+} ({100 * d / base["text"]:+.2f}%)'
        print(f'{mode}: text={row["text"]} objects={row["objects"]} object-bytes={row["object_bytes"]} slots={row["slots"]}{delta}')
        print(f'  duplicate-strong={len(row["duplicate_strong"])} target={row["target_dir"]} log={row["log"]}')
        if row['duplicate_strong']:
            print('  duplicate strong symbols:', *row['duplicate_strong'][:10], sep='\n    ')
        cal = repart_size.calibration(row['plan'], row['objects_detail'])
        if cal:
            print(f'  calibration rows={cal["n"]} live={cal["live_n"]} pearson={cal["pearson"]:.3f} live-pearson={cal["live_pearson"]:.3f} spearman={cal["spearman"]:.3f} inferred-text={cal["inferred"]} zero-by-role={cal["missing"]}')

if __name__ == '__main__':
    main()
