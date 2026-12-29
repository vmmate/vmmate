/* hookcall.dll: the native caller of `--hook-test methods|loader` (hooktest/full.rs), built for
 * ARM64EC by scripts/build-hookcall.sh. An indirect call from ARM64EC code goes through the
 * process's call checker, as every native caller's does: it follows an untouched fast-forward
 * thunk to the arm64 function and enters the emulator for anything else. */
typedef unsigned long long word;
typedef word(__stdcall *any)(word, word, word, word, word, word, word, word, word, word, word, word);

__declspec(dllexport) word __stdcall hc_call(any f, const word *a)
{
    return f(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11]);
}
