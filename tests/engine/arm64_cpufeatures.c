/* cpufeatures (crates/vmmate-cputopo src/arm.rs, VMMATE_NT_ON=cpufeatures): the ARM processor features a native
 * ARM64 app sees, one line each ("PF 34 = 1"); the outputs of the switch off and on compare with diff.
 * Built with llvm-mingw:  aarch64-w64-mingw32-clang -O2 arm64_cpufeatures.c -o arm64_cpufeatures.exe */
#include <windows.h>
#include <stdio.h>

int main(void)
{
    static const DWORD pf[] = { 18, 19, 24, 25, 27, 29, 30, 31, 34, 43, 44, 45, 62, 64, 65, 66, 67, 68, 70, 71 };
    for (unsigned int i = 0; i < sizeof(pf) / sizeof(pf[0]); i++)
        printf( "PF %lu = %d\n", pf[i], IsProcessorFeaturePresent( pf[i] ) ? 1 : 0 );
    return 0;
}
