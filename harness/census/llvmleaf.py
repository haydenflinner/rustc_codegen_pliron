#!/usr/bin/env python3
"""Stock rustc's LLVM time by leaf symbol, in areas (no frame pointers in
libLLVM, so this is self time only; ir-core/adt/analyses are not split).

usage: perf script -i stock.data -F period,ip,sym,dso | llvmleaf.py
"""
import sys, re, collections
G = [(n, re.compile(r)) for n, r in [
 ('inliner', r'Inlin|InlineCost|CallAnalyzer|CallGraphUpdater|LazyCallGraph'),
 ('regalloc', r'RegAlloc|RAGreedy|LiveInterval|LiveRange|SplitKit|SplitEditor|VirtRegMap|LiveVariables|LiveRegMatrix|InterferenceCache|SlotIndex|Spill|Coalescer|LiveDebugVariables|LiveIntervalUnion|CalcSpillWeights|VirtRegAux|PHIElimination|TwoAddress|MachineCopyProp|EvictionAdvisor|LiveStacks|RegisterClassInfo|MachineRegisterInfo'),
 ('isel', r'SelectionDAG|DAGCombiner|DAGISel|SDNode|SDValue|X86ISel|X86TargetLowering|ScheduleDAG|FastISel|DAGTypeLegalizer|SDep|SUnit|ISel|TargetLowering|InstrEmitter|MachineSched|ScheduleDAGInstrs'),
 ('mc/emit/debug', r'MCAssembler|MCObject|MCStreamer|AsmPrinter|ELFObjectWriter|Dwarf|DIE|MCExpr|MCFragment|MCCode|X86MCCodeEmitter|MCSection|MCContext|MCSymbol|raw_ostream|DwarfDebug|DebugLoc|DILocation|DbgVariable'),
 ('machine-other', r'Machine|X86|MachineBasicBlock|MachineInstr|TargetInstrInfo|BranchFolder|TailDup|MachineLICM|MachineCSE|PeepholeOpt|PrologEpilog|BlockPlacement'),
 ('instcombine/simplify', r'InstCombin|simplify[A-Z]|computeKnownBits|ConstantFold|ConstantExpr|KnownBits|isKnown|PatternMatch|InstSimplify|ValueTracking|computeOverflow|ConstantRange|isGuaranteed'),
 ('aa/memdep/gvn/dse', r'AAResult|alias\(|MemorySSA|MemoryDependence|GVN|DeadStore|eliminateDeadStores|getModRefInfo|PointerMayBeCaptured|Captur|MemoryLocation|DecomposedGEP|BasicAA|AAQueryInfo|NewGVN|EarlyCSE|MemCpyOpt|getUnderlyingObject|MemoryAccess'),
 ('sroa/mem2reg', r'SROA|PromoteMem|AllocaSlices|PromoteMemoryToRegister|mem2reg|AllocaInst'),
 ('cfg/jt/lvi', r'SimplifyCFG|simplifyCFG|JumpThread|LazyValueInfo|LVI|FoldBranch|SpeculativelyExecute|MergeBlock|CorrelatedValue|DomTreeUpdater'),
 ('loops/scev/vec', r'Loop|SCEV|ScalarEvolution|Vectoriz|SLP|LICM|IndVar|VPlan|VPRecipe|LoopAccess|unroll|Unroll'),
 ('analyses(dom/pm)', r'DomTree|Dominator|SemiNCA|AnalysisManager|PostDom|PassManager|PassModel|PassInstrumentation|BlockFrequency|BranchProbability|AssumptionCache|TargetLibraryInfo'),
 ('bitcode/thinlto/clone', r'Bitstream|Bitcode|BitcodeReader|MetadataLoader|FunctionImport|ThinLTO|Summary|IRMover|ValueMapper|CloneFunction|CloneBasicBlock|RemapInstruction|Linker'),
 ('ir-core', r'llvm::Value::|llvm::Use::|llvm::User::|Constant|Metadata|MDNode|MDString|llvm::Type::|LLVMContext|llvm::Instruction::|llvm::BasicBlock::|IRBuilder|llvm::Function::|ValueHandle|ValueSymbolTable|replaceAllUses|llvm::GlobalValue|PHINode|BinaryOperator|ICmpInst|CallBase|GetElementPtr|LoadInst|StoreInst|llvm::Module::|Attribute|Intrinsic|DataLayout|StructLayout|FunctionType|PointerType|IntegerType|SymbolTableListTraits|ilist|LLVMBuild|LLVM[A-Z][a-z]'),
 ('adt', r'DenseMap|SmallVector|SmallPtrSet|StringMap|FoldingSet|APInt|DenseSet|SetVector|BitVector|SparseBitVector|hash_combine|hashing|StringRef|Twine'),
 ('alloc', r'malloc|free|operator new|operator delete|realloc|calloc|BumpPtr|_int_|tcache|arena|^je_|_rjem'),
 ('memcpy', r'memcpy|memmove|memset|memcmp|strlen|bcmp'),
]]
tot = collections.Counter(); n = 0; leaf = None; period = 0; other = collections.Counter()
def acc():
    global leaf
    if leaf is None: return
    s, d = leaf
    if 'LLVM' not in d and not re.search(r'libc\.so', d):
        leaf = None; return
    for name, rx in G:
        if rx.search(s):
            tot[name] += period; break
    else:
        tot['other'] += period; other[s[:90]] += period
    leaf = None
first = False
for line in sys.stdin:
    if not line.startswith('\t'):
        acc()
        p = line.split()
        period = int(p[0]) if p and p[0].isdigit() else 0
        first = True; continue
    if first:
        m = re.match(r'\s+([0-9a-f]+)\s+(.*?)\s+\((.*)\)\s*$', line)
        if m: leaf = (m.group(2), m.group(3).rsplit('/',1)[-1])
        first = False
acc()
T = sum(tot.values())
print(f'LLVM/libc leaf samples {T/1e9:.1f}G')
for k, v in tot.most_common(): print(f'  {k:24s} {v/1e9:7.1f}G {100*v/T:5.1f}%')
print('top other:'); [print(f'  {v/1e9:6.2f}G {s}') for s, v in other.most_common(12)]
