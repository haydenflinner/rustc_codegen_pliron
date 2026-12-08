#!/usr/bin/env python3
import importlib.util, sys, os, subprocess, tempfile, time, json
root=os.getcwd()
spec=importlib.util.spec_from_file_location('ctime','harness/ctime.py')
m=importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
inp=sys.argv[1]; backend=sys.argv[2]; out=sys.argv[3]; rounds=int(sys.argv[4])
variants=json.load(open(sys.argv[5]))
args=m.inputs()[inp]
rows=[]
for rnd in range(rounds):
  for name,envx in variants:
    with tempfile.TemporaryDirectory() as tmp:
      cmd=[m.RUSTC,'-O','--out-dir',tmp,*args,'-Zcodegen-backend='+backend]
      env=dict(os.environ,RUSTUP_TOOLCHAIN=m.TOOLCHAIN,RUSTC_ICE=root+'/target/ices',PLIRON_IRCOMPACT='0')
      env.update(envx)
      t=time.time(); p=subprocess.Popen(cmd,env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
      _,st,ru=os.wait4(p.pid,0); wall=time.time()-t; rc=os.waitstatus_to_exitcode(st)
      rows.append(dict(round=rnd,name=name,rc=rc,wall=wall,cpu=ru.ru_utime+ru.ru_stime))
      print(rnd,name,'rc',rc,'wall',round(wall,3),'cpu',round(ru.ru_utime+ru.ru_stime,3),flush=True)
json.dump(rows,open(out,'w'),indent=1)
