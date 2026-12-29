/* x86_page_border.exe (x64 and i386): loads across the border of two 4 KiB pages of one 16 KiB host page
 * whose protections were changed separately. When the host pages differed in execute rights, macOS kept
 * only one of them mapped and such a load never finished (engine patch arm64ec/0099).
 * Prints "border: 0 hang(s)" and exits 0 when every load finishes.
 */
#include <windows.h>
#include <stdio.h>
static BYTE *g; static volatile LONG done;
static DWORD WINAPI rd(void *a){ volatile ULONG64 v=*(volatile ULONG64*)(g+0x2000-6); (void)v; done=1; return 0; }
static int cross(void){ done=0; HANDLE t=CreateThread(NULL,0,rd,0,0,NULL); int r=WaitForSingleObject(t,2000)!=WAIT_OBJECT_0; if (r) { TerminateThread(t,0); WaitForSingleObject(t,2000);} CloseHandle(t); return r; }
int main(void)
{ static const struct { const char *n; DWORD c; int first; DWORD p1,p2; } T[]={
   {"rx+rx, then second rw written",PAGE_EXECUTE_READ,1,PAGE_READWRITE,0},{"rx+rx, then second none, rx again",PAGE_EXECUTE_READ,1,PAGE_NOACCESS,PAGE_EXECUTE_READ},
   {"rwx+rwx, then second rx",PAGE_EXECUTE_READWRITE,1,PAGE_EXECUTE_READ,0},{"rw+rw, then second r",PAGE_READWRITE,1,PAGE_READONLY,0}};
  int bad=0; for (int i=0;i<4;i++) { DWORD x; g=VirtualAlloc(NULL,0x10000,MEM_RESERVE,PAGE_NOACCESS); VirtualAlloc(g+0x1000,0x2000,MEM_COMMIT,T[i].c); int a=cross();
    VirtualProtect(g+0x2000,0x1000,T[i].p1,&x); if (T[i].p1==PAGE_READWRITE) g[0x2000]=1; if (T[i].p2) VirtualProtect(g+0x2000,0x1000,T[i].p2,&x);
    int b=cross(); bad+=a+b; printf("%s: before %s, after %s\n",T[i].n,a?"HANGS":"ok",b?"HANGS":"ok"); fflush(stdout); VirtualFree(g,0,MEM_RELEASE); }
  printf("border: %d hang(s)\n",bad); return bad; }
