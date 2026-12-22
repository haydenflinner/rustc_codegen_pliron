#!/bin/zsh
# genus.sh CRATE: llvm + ablation variants, then the residual table
H=${0:A:h}; C=$1; cd $H; O=${SIZGENUS_OUT:-${H:h:h}/target/sizgenus}
DUP=PLIRON_JUMPTHREAD=0,PLIRON_PUNROLL=0,PLIRON_UNSWITCH=0,PLIRON_PEEL=0,PLIRON_UNROLL=0,PLIRON_UNROLL2=0,PLIRON_TAILDUP=0,PLIRON_BCHECK=0
[[ -d $O/$C-llvm ]] || ./b.py $C llvm llvm
[[ -d $O/$C-base ]] || ./b.py $C pliron base
./abl.py $C dup0:$DUP mf0:PLIRON_MEMFAST=0 emit0:PLIRON_FNALIGN=4,PLIRON_ALIGN=0 wc0:PLIRON_INLINE_WARMCALLS=0 comp:$DUP,PLIRON_MEMFAST=0,PLIRON_FNALIGN=4,PLIRON_ALIGN=0 | tail -7
python3 an.py $C-llvm $C-comp 12 | cut -c1-170
python3 mv.py $C-llvm $C-comp
