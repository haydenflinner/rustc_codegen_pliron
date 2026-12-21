// Exact live-heap and footprint sampler for a rustc process (macOS).
//
//   clang -O2 -dynamiclib -o target/heapprof/liblive.dylib harness/heapprof/live.c
//   DYLD_INSERT_LIBRARIES=.../liblive.dylib JESAMPLE_OUT=/tmp/x rustc ...
//
// Interposes the malloc family and keeps the exact live total of
// malloc_size() (so reserved but untouched capacity counts in full). Writes
// `<out>.<pid>`: `ms live_MiB footprint_MiB rss_MiB` every JESAMPLE_MS (5) ms
// and a final `MAX live= footprint= rss= live_at_fp= nalloc=` line.
#include <malloc/malloc.h>
#include <stdlib.h>
#include <stdio.h>
#include <stdatomic.h>
#include <pthread.h>
#include <unistd.h>
#include <time.h>
#include <string.h>
#include <libproc.h>
#include <sys/resource.h>
static _Atomic long live, peak, nalloc;
static inline void add(long n){ long v = atomic_fetch_add_explicit(&live, n, memory_order_relaxed)+n; long p = atomic_load_explicit(&peak, memory_order_relaxed); while (v>p && !atomic_compare_exchange_weak(&peak,&p,v)); }
void *my_malloc(size_t n){ void *p=malloc(n); if(p){add(malloc_size(p)); atomic_fetch_add_explicit(&nalloc,1,memory_order_relaxed);} return p; }
void *my_calloc(size_t a,size_t b){ void *p=calloc(a,b); if(p){add(malloc_size(p));atomic_fetch_add_explicit(&nalloc,1,memory_order_relaxed);} return p; }
void my_free(void *p){ if(p) add(-(long)malloc_size(p)); free(p); }
void *my_realloc(void *q,size_t n){ long o = q? malloc_size(q):0; void *p=realloc(q,n); if(p){add((long)malloc_size(p)-o);} else if(n==0 && q) add(-o); return p; }
int my_pm(void **r,size_t a,size_t n){ int e=posix_memalign(r,a,n); if(!e&&*r){add(malloc_size(*r));atomic_fetch_add_explicit(&nalloc,1,memory_order_relaxed);} return e; }
void *my_aa(size_t a,size_t n){ void *p=aligned_alloc(a,n); if(p){add(malloc_size(p));atomic_fetch_add_explicit(&nalloc,1,memory_order_relaxed);} return p; }
#define I(n,o) __attribute__((used)) static struct{const void*a;const void*b;} _i_##o __attribute__((section("__DATA,__interpose")))={(const void*)n,(const void*)o};
I(my_malloc,malloc) I(my_calloc,calloc) I(my_free,free) I(my_realloc,realloc) I(my_pm,posix_memalign) I(my_aa,aligned_alloc)
static FILE *out; static double t0; static long pfp, prss, plive_at_pfp;
static double now(){struct timespec ts; clock_gettime(CLOCK_MONOTONIC,&ts); return ts.tv_sec*1e3+ts.tv_nsec/1e6;}
static void samp(int final){ struct rusage_info_v4 ri; proc_pid_rusage(getpid(), RUSAGE_INFO_V4, (rusage_info_t*)&ri);
 struct proc_taskinfo ti; proc_pidinfo(getpid(), PROC_PIDTASKINFO, 0, &ti, sizeof ti);
 long fp = ri.ri_phys_footprint>>20, rss=ti.pti_resident_size>>20, l = atomic_load(&live)>>20;
 if(fp>pfp){pfp=fp; plive_at_pfp=l;} if(rss>prss)prss=rss;
 if(out && !final) fprintf(out,"%.0f %ld %ld %ld\n", now()-t0, l, fp, rss); }
static void *thr(void*a){ int ms = getenv("JESAMPLE_MS")?atoi(getenv("JESAMPLE_MS")):5; for(;;){ samp(0); usleep(ms*1000);} return 0; }
static void fin(void){ samp(1); if(out){ fprintf(out,"MAX live=%ld footprint=%ld rss=%ld live_at_fp=%ld nalloc=%ld\n", atomic_load(&peak)>>20, pfp, prss, plive_at_pfp, atomic_load(&nalloc)); fclose(out);} }
__attribute__((constructor)) static void init(void){ const char *o=getenv("JESAMPLE_OUT"); if(!o) return; char b[1024]; snprintf(b,sizeof b,"%s.%d",o,getpid()); out=fopen(b,"w"); t0=now(); pthread_t t; pthread_create(&t,0,thr,0); atexit(fin); }
