#!/usr/bin/env python3
import importlib.util, sys, os, subprocess, tempfile, time
root=os.getcwd()
spec=importlib.util.spec_from_file_location('ctime','harness/ctime.py')
m=importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
name=sys.argv[1]; backend=sys.argv[2]; log=sys.argv[3]
args=m.inputs()[name]
with tempfile.TemporaryDirectory() as tmp:
    cmd=[m.RUSTC,'-O','--out-dir',tmp,*args]
    if backend!='llvm': cmd.append('-Zcodegen-backend='+backend)
    env=dict(os.environ,RUSTUP_TOOLCHAIN=m.TOOLCHAIN,RUSTC_ICE=root+'/target/ices',PLIRON_TIMING='1')
    t=time.time()
    with open(log,'w') as f:
        p=subprocess.run(cmd,env=env,stdout=f,stderr=subprocess.STDOUT)
    print(name,backend,'rc',p.returncode,'wall',time.time()-t)
