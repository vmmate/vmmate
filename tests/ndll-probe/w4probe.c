/* W4 engine probe: the i686 DLL whose exports provider.c serves. Each x86 body returns its own
 * sentinel, so a result shows which side answered. */
#define X __declspec(dllexport) unsigned __stdcall

X Sum9(unsigned a1, unsigned a2, unsigned a3, unsigned a4, unsigned a5, unsigned a6, unsigned a7,
       unsigned a8, unsigned a9)
{
    (void)a1; (void)a2; (void)a3; (void)a4; (void)a5; (void)a6; (void)a7; (void)a8; (void)a9;
    return 0xb0d1;
}
X TailTarget(unsigned x) { return x ^ 0x7a11; }
X Tail1(unsigned x) { (void)x; return 0xb0d2; }
X Fault1(const volatile unsigned *p) { (void)p; return 0xb0d3; }
X Out1(volatile unsigned *p, unsigned v)
{
    *p = v;
    return 0xb0d4;
}
