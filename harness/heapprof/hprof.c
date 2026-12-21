// Sampled heap profiler for a rustc process (macOS; massif-style, no
// jemalloc stats needed: rustc's bundled jemalloc is built without them).
//
//   clang -O2 -dynamiclib -o target/heapprof/libhprof.dylib harness/heapprof/hprof.c
//   DYLD_INSERT_LIBRARIES=.../libhprof.dylib HPROF_OUT=/tmp/x rustc ...
//   python3 harness/heapprof/hpsym.py /tmp/x.<pid>.prof --outer
//
// Interposes the malloc family; samples about one allocation per RATE bytes
// (blocks of RATE or more always) with a backtrace and keeps live sampled
// bytes per stack. A thread checks every 5 ms and snapshots the per-stack
// live bytes whenever the footprint or the sampled heap grew; the snapshot
// with the most *resident* sampled bytes is written at exit. Large blocks are
// weighed by their resident pages (mincore), so reserved but untouched
// capacity (`Context::reserve_ir`) counts only once touched. Also writes
// `<out>.<pid>.ts`: `ms sampled_live_MiB footprint_MiB` every 5 ms.
// harness/heapprof/README.md; docs/history/2026-12-21-compile-mem-attrib.md.
#include <malloc/malloc.h>
#include <stdlib.h>
#include <stdio.h>
#include <stdatomic.h>
#include <pthread.h>
#include <unistd.h>
#include <string.h>
#include <execinfo.h>
#include <sys/mman.h>
#include <mach-o/dyld.h>
#include <libproc.h>
#include <time.h>
#define RATE (64*1024)
#define NSTRIPE 4096
#define NBUCK 1024
#define MAXNODE (1<<23)
#define MAXSTK (1<<18)
#define DEPTH 40
typedef struct { void *p; int next; int stk; long w; } Node;
static Node *nodes; static _Atomic int nnode = 1;
static int *heads; static _Atomic int *slock;
typedef struct { unsigned long h; int n; void *f[DEPTH]; } Stk;
static Stk *stks; static _Atomic int nstk = 1; static int *stkhash; static _Atomic int stklock;
static _Atomic long *stklive; static long *snap; static _Atomic long tot;
static double snapt; static long snapfp;
static __thread long until = RATE/2; static __thread int inrec;
static int on;
static double t0; static double nowms(){struct timespec ts; clock_gettime(CLOCK_MONOTONIC,&ts); return ts.tv_sec*1e3+ts.tv_nsec/1e6;}
static inline void lk(_Atomic int *l){ int z; do { z=0; } while(!atomic_compare_exchange_weak_explicit(l,&z,1,memory_order_acquire,memory_order_relaxed)); }
static inline void ul(_Atomic int *l){ atomic_store_explicit(l,0,memory_order_release); }
static inline unsigned long hp(void *p){ unsigned long x=(unsigned long)p>>4; x^=x>>17; x*=0xed5ad4bbUL; x^=x>>11; return x; }
static int stkid(void **f, int n){ unsigned long h=1469598103934665603UL; for(int i=0;i<n;i++){h^=(unsigned long)f[i]; h*=1099511628211UL;}
  lk(&stklock); unsigned long b=h&(MAXSTK*2-1); int id;
  for(;;){ id=stkhash[b]; if(!id) break; if(stks[id].h==h && stks[id].n==n && !memcmp(stks[id].f,f,n*sizeof(void*))) { ul(&stklock); return id; } b=(b+1)&(MAXSTK*2-1);} 
  id=atomic_load(&nstk); if(id>=MAXSTK-1){ul(&stklock); return 0;} atomic_store(&nstk,id+1); stks[id].h=h; stks[id].n=n; memcpy(stks[id].f,f,n*sizeof(void*)); stkhash[b]=id; ul(&stklock); return id; }
static void rec(void *p, long sz){ if(inrec) return; inrec=1; long w; if(sz>=RATE) w=sz; else { until-=sz; if(until>=0){inrec=0;return;} until+=RATE; w=RATE; }
  void *f[DEPTH+2]; int n=backtrace(f,DEPTH+2); int id=stkid(f+2, n>2?n-2:0); if(!id){inrec=0;return;}
  int ni=atomic_fetch_add(&nnode,1); if(ni>=MAXNODE){inrec=0;return;}
  unsigned long h=hp(p); int s=h&(NSTRIPE-1), b=(h>>12)&(NBUCK-1);
  nodes[ni].p=p; nodes[ni].stk=id; nodes[ni].w=w; lk(&slock[s]); nodes[ni].next=heads[s*NBUCK+b]; heads[s*NBUCK+b]=ni; ul(&slock[s]);
  atomic_fetch_add_explicit(&stklive[id],w,memory_order_relaxed); atomic_fetch_add_explicit(&tot,w,memory_order_relaxed); inrec=0; }
static void unrec(void *p){ unsigned long h=hp(p); int s=h&(NSTRIPE-1), b=(h>>12)&(NBUCK-1); int *pp; lk(&slock[s]); pp=&heads[s*NBUCK+b];
  while(*pp){ Node *nd=&nodes[*pp]; if(nd->p==p){ int id=nd->stk; long w=nd->w; *pp=nd->next; ul(&slock[s]); atomic_fetch_sub_explicit(&stklive[id],w,memory_order_relaxed); atomic_fetch_sub_explicit(&tot,w,memory_order_relaxed); return;} pp=&nd->next; } ul(&slock[s]); }
void *my_malloc(size_t n){ void *p=malloc(n); if(p&&on) rec(p,malloc_size(p)); return p; }
void *my_calloc(size_t a,size_t b){ void *p=calloc(a,b); if(p&&on) rec(p,malloc_size(p)); return p; }
void my_free(void *p){ if(p&&on) unrec(p); free(p); }
void *my_realloc(void *q,size_t n){ if(q&&on) unrec(q); void *p=realloc(q,n); if(p&&on) rec(p,malloc_size(p)); return p; }
int my_pm(void **r,size_t a,size_t n){ int e=posix_memalign(r,a,n); if(!e&&*r&&on) rec(*r,malloc_size(*r)); return e; }
void *my_aa(size_t a,size_t n){ void *p=aligned_alloc(a,n); if(p&&on) rec(p,malloc_size(p)); return p; }
#define I(n,o) __attribute__((used)) static struct{const void*a;const void*b;} _i_##o __attribute__((section("__DATA,__interpose")))={(const void*)n,(const void*)o};
I(my_malloc,malloc) I(my_calloc,calloc) I(my_free,free) I(my_realloc,realloc) I(my_pm,posix_memalign) I(my_aa,aligned_alloc)
static FILE *ts; static long snapres, snapvirt; static unsigned char *mvec; static long bestfp;
static long resident(void *p, long n){ unsigned long pg=16384; unsigned long a=(unsigned long)p & ~(pg-1); unsigned long e=((unsigned long)p+n+pg-1)&~(pg-1);
  long np=(e-a)/pg; if(np>(1<<20)) np=1<<20; if(mincore((void*)a,np*pg,(char*)mvec)!=0) return 0; long r=0; for(long i=0;i<np;i++) if(mvec[i]&1) r++; long rb=r*pg; return rb<n?rb:n; }
static long *tmp; static long bestres;
static void snapshot(double t, long fp){ int n=atomic_load(&nstk); long *snap0=snap; snap=tmp; memset(snap,0,sizeof(long)*n); long res=0, virt=0;
  for(int s=0;s<NSTRIPE;s++){ lk(&slock[s]); for(int b=0;b<NBUCK;b++){ for(int i=heads[s*NBUCK+b]; i; i=nodes[i].next){ Node *nd=&nodes[i]; long w=nd->w; long r = w>=RATE && w!=RATE ? resident(nd->p,w) : w; if(nd->stk<n) snap[nd->stk]+=r; res+=r; virt+=w; } } ul(&slock[s]); }
  if(res>bestres){ bestres=res; tmp=snap0; snapres=res; snapvirt=virt; snapt=t; snapfp=fp; } else { tmp=snap; snap=snap0; } }
static void *thr(void *a){ for(;;){ long t=atomic_load(&tot); struct rusage_info_v4 ri; proc_pid_rusage(getpid(), RUSAGE_INFO_V4, (rusage_info_t*)&ri);
  long fp=ri.ri_phys_footprint>>20; double tm=nowms()-t0;
  if(ts) fprintf(ts,"%.0f %ld %ld\n", tm, t>>20, fp);
  static long lastt; if(fp>bestfp+1 || t>lastt+(1L<<20)){ if(fp>bestfp) bestfp=fp; if(t>lastt) lastt=t; snapshot(tm,fp); }
  usleep(5000);} return 0; }
static char outp[1024];
static void fin(void){ on=0; char b[1100]; snprintf(b,sizeof b,"%s.prof",outp); FILE *o=fopen(b,"w"); if(!o) return;
  fprintf(o,"PEAK heap resident=%ld MiB at %.0f ms (footprint then %ld, max %ld) virt=%ld\n", snapres>>20, snapt, snapfp, bestfp, snapvirt>>20);
  for(uint32_t i=0;i<_dyld_image_count();i++) fprintf(o,"IMG %p %s\n",(void*)_dyld_get_image_header(i),_dyld_get_image_name(i));
  int n=atomic_load(&nstk); for(int i=1;i<n;i++) if(snap[i]>0){ fprintf(o,"S %ld",snap[i]); for(int j=0;j<stks[i].n;j++) fprintf(o," %p",stks[i].f[j]); fprintf(o,"\n"); }
  fclose(o); if(ts) fclose(ts); }
__attribute__((constructor)) static void init(void){ const char *o=getenv("HPROF_OUT"); if(!o) return; snprintf(outp,sizeof outp,"%s.%d",o,getpid());
  nodes=mmap(0,sizeof(Node)*(size_t)MAXNODE,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  heads=mmap(0,sizeof(int)*NSTRIPE*NBUCK,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  slock=mmap(0,sizeof(int)*NSTRIPE,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  stks=mmap(0,sizeof(Stk)*(size_t)MAXSTK,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  stkhash=mmap(0,sizeof(int)*MAXSTK*2,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  mvec=mmap(0,1<<20,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  stklive=mmap(0,sizeof(long)*MAXSTK,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  tmp=mmap(0,sizeof(long)*MAXSTK,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  snap=mmap(0,sizeof(long)*MAXSTK,PROT_READ|PROT_WRITE,MAP_ANON|MAP_PRIVATE,-1,0);
  char b[1100]; snprintf(b,sizeof b,"%s.ts",outp); ts=fopen(b,"w"); t0=nowms(); on=1; pthread_t t; pthread_create(&t,0,thr,0); atexit(fin); }
