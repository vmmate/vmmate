#include <windows.h>
#include <fdi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
static unsigned char *cab; static size_t cablen, cabpos;
static HANDLE dumpf = INVALID_HANDLE_VALUE; static unsigned long long total;
static FNALLOC(a){return malloc(cb);}
static FNFREE(f){free(pv);}
static FNOPEN(o){ size_t n=strlen(pszFile); if (n>4 && !_stricmp(pszFile+n-4, ".cab")) {cabpos=0; return 1;} return 2;}
static FNREAD(r){ if(hf==1){ size_t n = cablen-cabpos; if (n>cb) n=cb; memcpy(pv, cab+cabpos, n); cabpos+=n; return n;} return 0;}
static FNWRITE(w){ total += cb; if (dumpf != INVALID_HANDLE_VALUE && hf==2) {DWORD wr; WriteFile(dumpf,pv,cb,&wr,0);} return cb;}
static FNCLOSE(c){return 0;}
static FNSEEK(s){ if(hf==1){ if(seektype==SEEK_SET) cabpos=dist; else if(seektype==SEEK_CUR) cabpos+=dist; else cabpos=cablen+dist; return cabpos;} return 0;}
static FNFDINOTIFY(n){ switch(fdint){ case fdintCOPY_FILE: return 2; case fdintCLOSE_FILE_INFO: return TRUE; default: return 0; } }
int main(int argc, char **argv){
  FILE *fp = fopen(argv[1], "rb"); if(!fp) return 2;
  fseek(fp,0,SEEK_END); cablen=ftell(fp); fseek(fp,0,SEEK_SET); cab=malloc(cablen); fread(cab,1,cablen,fp); fclose(fp);
  if (argc>2) dumpf = CreateFileA(argv[2], GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0);
  ERF erf; HFDI h = FDICreate(a,f,o,r,w,c,s,cpu80386,&erf);
  LARGE_INTEGER fq,t0,t1; QueryPerformanceFrequency(&fq); QueryPerformanceCounter(&t0);
  BOOL ok = FDICopy(h, "bench.cab", "", 0, n, NULL, NULL);
  QueryPerformanceCounter(&t1);
  double sec = (double)(t1.QuadPart-t0.QuadPart)/fq.QuadPart;
  FILETIME ct,et,kt,ut; GetProcessTimes(GetCurrentProcess(),&ct,&et,&kt,&ut);
  double user = ((ULONGLONG)ut.dwHighDateTime<<32|ut.dwLowDateTime)/1e7;
  printf("wine %s: ok %d out %llu bytes %.3f s %.1f MB/s (process user %.3f s)\n", argv[1], ok, total, sec, total/sec/1e6, user);
  if (dumpf != INVALID_HANDLE_VALUE) CloseHandle(dumpf);
  return ok?0:1;
}
