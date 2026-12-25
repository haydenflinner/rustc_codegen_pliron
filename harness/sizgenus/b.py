#!/usr/bin/env python3
"""b.py NAME llvm|pliron TAG [K=V..]: build one ctime input (pinned, release dylib, STEPCACHE=0) into target/sizgenus/NAME-TAG, extract the rlib objects, print __text bytes."""
import sys, os, subprocess, shutil
ROOT=os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, ROOT+'/harness'); sys.argv_saved=sys.argv; 
import ctime
name, side, tag = sys.argv[1:4]
xenv = dict(kv.split('=',1) for kv in sys.argv[4:])
args = ctime.inputs()[name]; xenv.update(ctime._INPUT_ENV.get(name) or {})
out = os.path.join(os.environ.get('SIZGENUS_OUT', os.path.join(ROOT,'target','sizgenus')), f'{name}-{tag}')
shutil.rmtree(out, ignore_errors=True); os.makedirs(out)
backend = None if side=='llvm' else (os.environ.get('SIZGENUS_BACKEND') or ROOT+'/target/release/librustc_codegen_pliron.'+('dylib' if sys.platform=='darwin' else 'so'))
xenv.setdefault('PLIRON_STEPCACHE','0')
dt, rss, size, err = ctime.time_one(args, backend, out, xenv)
if err: print(err); sys.exit(1)
objs = os.path.join(out, 'o'); os.makedirs(objs)
for f in os.listdir(out):
    if f.endswith('.rlib'):
        subprocess.run(['ar','x',os.path.join(out,f)], cwd=objs)
print(name, tag, size, f'{dt:.1f}s')
