/* w11_rename.h: force-included into Wine 11.0's dlls/ntdll/heap.c for the oracle's baseline hx.dll, so
 * its heap exports become w11_Rtl* and never collide with the host ntdll's. */
#define RtlCreateHeap w11_RtlCreateHeap
#define RtlDestroyHeap w11_RtlDestroyHeap
#define RtlAllocateHeap w11_RtlAllocateHeap
#define RtlFreeHeap w11_RtlFreeHeap
#define RtlReAllocateHeap w11_RtlReAllocateHeap
#define RtlSizeHeap w11_RtlSizeHeap
#define RtlValidateHeap w11_RtlValidateHeap
#define RtlWalkHeap w11_RtlWalkHeap
#define RtlLockHeap w11_RtlLockHeap
#define RtlUnlockHeap w11_RtlUnlockHeap
#define RtlCompactHeap w11_RtlCompactHeap
#define RtlQueryHeapInformation w11_RtlQueryHeapInformation
#define RtlSetHeapInformation w11_RtlSetHeapInformation
#define RtlGetUserInfoHeap w11_RtlGetUserInfoHeap
#define RtlSetUserValueHeap w11_RtlSetUserValueHeap
#define RtlSetUserFlagsHeap w11_RtlSetUserFlagsHeap
#define RtlGetProcessHeaps w11_RtlGetProcessHeaps
#define RtlQueryProcessHeapInformation w11_RtlQueryProcessHeapInformation
