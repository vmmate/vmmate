/* arm64ec_private_code.exe (ARM64EC): native code in private memory allocated with
 * MEM_EXTENDED_PARAMETER_EC_CODE runs, also when the attribute comes only with the commit
 * (engine patch arm64ec/0099 takes host execute rights from other private memory).
 * Prints "ec: 0 bad" and exits 0.
 */
#include <windows.h>
#include <stdio.h>
typedef PVOID (WINAPI *VA2)(HANDLE,PVOID,SIZE_T,ULONG,ULONG,MEM_EXTENDED_PARAMETER*,ULONG);
int main(void)
{ VA2 va=(VA2)GetProcAddress(GetModuleHandleA("kernelbase.dll"),"VirtualAlloc2"); MEM_EXTENDED_PARAMETER p={0}; p.Type=5; p.ULong64=0x40; DWORD x; static const DWORD code[]={0x52800540,0xd65f03c0}; int bad=0;
  for (int i=0;i<3;i++) { BYTE *b;
    if (i==0) b=va(0,0,0x10000,MEM_RESERVE|MEM_COMMIT,PAGE_READWRITE,&p,1);
    else { b=VirtualAlloc(0,0x10000,MEM_RESERVE,PAGE_NOACCESS); if (i==2) { VirtualAlloc(b+0x8000,0x1000,MEM_COMMIT,PAGE_EXECUTE_READ);} b=va(0,b,0x2000,MEM_COMMIT,PAGE_READWRITE,&p,1); }
    if (!b) { printf("case %d alloc err %lu\n",i,GetLastError()); bad++; continue; }
    memcpy(b,code,8); if (!VirtualProtect(b,0x1000,PAGE_EXECUTE_READ,&x)) printf("vp err\n"); FlushInstructionCache(GetCurrentProcess(),b,8);
    int r=((int(*)(void))b)(); printf("case %d native code returns %d\n",i,r); bad+=r!=42; fflush(stdout); }
  printf("ec: %d bad\n",bad); return bad; }
