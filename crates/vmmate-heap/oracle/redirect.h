/* redirect.h: included by heaptest.c after the Windows headers and before Wine's kernel32 heap test, so
 * the heap API resolves to hx.dll, which is either vmmate-heap or Wine 11.0's heap.c (oracle/README.md).
 * GetProcessHeap is an inline TEB read under __WINESRC__; the macro replaces it at each call site. */
#define HX_IMPORT __declspec(dllimport)
HX_IMPORT LPVOID WINAPI hx_HeapAlloc( HANDLE, DWORD, SIZE_T );
HX_IMPORT LPVOID WINAPI hx_HeapReAlloc( HANDLE, DWORD, LPVOID, SIZE_T );
HX_IMPORT BOOL WINAPI hx_HeapFree( HANDLE, DWORD, LPVOID );
HX_IMPORT SIZE_T WINAPI hx_HeapSize( HANDLE, DWORD, LPCVOID );
HX_IMPORT HANDLE WINAPI hx_HeapCreate( DWORD, SIZE_T, SIZE_T );
HX_IMPORT BOOL WINAPI hx_HeapDestroy( HANDLE );
HX_IMPORT BOOL WINAPI hx_HeapValidate( HANDLE, DWORD, LPCVOID );
HX_IMPORT BOOL WINAPI hx_HeapWalk( HANDLE, PROCESS_HEAP_ENTRY * );
HX_IMPORT BOOL WINAPI hx_HeapLock( HANDLE );
HX_IMPORT BOOL WINAPI hx_HeapUnlock( HANDLE );
HX_IMPORT SIZE_T WINAPI hx_HeapCompact( HANDLE, DWORD );
HX_IMPORT BOOL WINAPI hx_HeapSummary( HANDLE, DWORD, LPHEAP_SUMMARY );
HX_IMPORT BOOL WINAPI hx_HeapQueryInformation( HANDLE, HEAP_INFORMATION_CLASS, PVOID, SIZE_T, PSIZE_T );
HX_IMPORT BOOL WINAPI hx_HeapSetInformation( HANDLE, HEAP_INFORMATION_CLASS, PVOID, SIZE_T );
HX_IMPORT HANDLE WINAPI hx_GetProcessHeap( void );
HX_IMPORT DWORD WINAPI hx_GetProcessHeaps( DWORD, HANDLE * );
HX_IMPORT FARPROC WINAPI hx_GetProcAddress( HMODULE, LPCSTR );
HX_IMPORT NTSTATUS WINAPI hx_RtlWalkHeap( HANDLE, void * );
#define RtlWalkHeap hx_RtlWalkHeap
#define HeapAlloc hx_HeapAlloc
#define HeapReAlloc hx_HeapReAlloc
#define HeapFree hx_HeapFree
#define HeapSize hx_HeapSize
#define HeapCreate hx_HeapCreate
#define HeapDestroy hx_HeapDestroy
#define HeapValidate hx_HeapValidate
#define HeapWalk hx_HeapWalk
#define HeapLock hx_HeapLock
#define HeapUnlock hx_HeapUnlock
#define HeapCompact hx_HeapCompact
#define HeapSummary hx_HeapSummary
#define HeapQueryInformation hx_HeapQueryInformation
#define HeapSetInformation hx_HeapSetInformation
#define GetProcessHeap hx_GetProcessHeap
#define GetProcessHeaps hx_GetProcessHeaps
#define GetProcAddress hx_GetProcAddress
