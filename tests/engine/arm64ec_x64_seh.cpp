// arm64ec_x64_seh.exe: frame-based exception dispatch through x86-64 frames on the ARM64EC engine
// (arm64-wine.md section 10.4). Each step prints before and after, so a hang shows where:
//   1. OutputDebugStringA: kernelbase raises DBG_PRINTEXCEPTION_C and catches it in its own
//      __except, below x64 frames on the stack;
//   2. RaiseException caught by an SEH handler of x64 code (__C_specific_handler via __try/__except
//      as llvm-mingw implements it for C: here a C++ catch(...) with -fms-extensions is not used;
//      the program uses the C++ path instead, see 3);
//   3. a C++ throw caught by catch in x64 code (libunwind/libgcc: RaiseException + the language
//      handler, two-phase unwind through x64 frames).
// "x64 seh: OK", exit 0.
//
// Build (VMM_ARM64EC=1 engine/build-arm64.sh <work-dir> hello does this):
//   x86_64-w64-mingw32-clang++ -O1 -o arm64ec_x64_seh.exe arm64ec_x64_seh.cpp
#include <cstdio>
#include <stdexcept>
#include <windows.h>

static int __attribute__((noinline)) thrower(int depth)
{
    if (depth == 0) throw std::runtime_error("deep");
    return thrower(depth - 1) + 1;
}

int main()
{
    int ok = 1;
    setvbuf(stdout, nullptr, _IONBF, 0);
    printf("1: OutputDebugStringA ...\n");
    OutputDebugStringA("vmmate x64 seh probe\n");
    printf("1: returned\n");

    printf("3: C++ throw through 5 frames ...\n");
    try
    {
        thrower(5);
        ok = 0;
    }
    catch (const std::exception &e)
    {
        printf("3: caught \"%s\"\n", e.what());
    }
    printf("x64 seh: %s\n", ok ? "OK" : "FAIL");
    return ok ? 0 : 1;
}
