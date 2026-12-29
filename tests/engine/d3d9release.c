/* d3d9release: Direct3D 9 device reference-count probe for bound surface levels,
 * QueryInterface on forwarded/implicit objects, and multithreaded release races.
 *
 * Cases (64x64 windowed D3DCREATE_MULTITHREADED device; each checks that the
 * device refcount read as AddRef/Release returns to its pre-case baseline):
 *   1. level_addref, level_qi: DEFAULT 64x64 RENDERTARGET texture bound at
 *      stage 0 with external refs dropped on tex and level 0; AddRef or
 *      QueryInterface(IID_IDirect3DSurface9) on level 0 (used after its last
 *      reference on purpose; only the binding keeps the texture), Release,
 *      then unbind.
 *   2. level_rt: same setup (using level 0 after its last reference on
 *      purpose; only the binding keeps the texture), then
 *      SetRenderTarget(0, level), restore original back buffer, then
 *      SetTexture(0, NULL).
 *   3. qi_level_held: MANAGED texture (count 1), GetSurfaceLevel (2),
 *      QueryInterface(IDirect3DSurface9, IDirect3DResource9) on level (3 -> 2),
 *      QueryInterface(IUnknown) then IDirect3DSurface9 through that IUnknown
 *      (texture count +1 while held), release all.
 *   4. qi_cube_face, qi_volume_level: CreateCubeTexture + GetCubeMapSurface
 *      and CreateVolumeTexture + GetVolumeLevel, then QueryInterface for own
 *      interface (1 -> 2 -> 3 -> 2; SKIP if creation fails).
 *   5. qi_backbuffer, qi_swapchain: GetBackBuffer / GetSwapChain(0) (count 1),
 *      QueryInterface for own interface (2), Release (1), Release (0).
 *   6. race_unbind: 20000 rounds racing worker Release of a 4x4 MANAGED
 *      texture's last external ref against main SetTexture(0, NULL).
 *   7. race_stateblock: 5000 rounds racing worker Release of a 4x4 MANAGED
 *      texture against main Release of the state block holding its last bind.
 *   8. race_reset: 50 rounds racing worker Release of GetBackBuffer(0) against
 *      main Reset with the same present parameters (retrying once on
 *      D3DERR_INVALIDCALL after the worker completes).
 *   9. last: final IDirect3DDevice9::Release must return 0.
 *
 * Build:
 *   i686-w64-mingw32-gcc -O2 -Wall -Werror -static-libgcc -o d3d9release.exe tests/engine/d3d9release.c -ld3d9
 *   x86_64-w64-mingw32-gcc -O2 -Wall -Werror -static-libgcc -o d3d9release.exe tests/engine/d3d9release.c -ld3d9
 * Run: d3d9release.exe [case name...] (no name: every case)
 * Exit: 0 pass, 1 fail, 2 no IDirect3D9, 3 no device.
 */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <d3d9.h>

#define DIM                64
#define RACE_BATCH         64
#define RACE_UNBIND_ROUNDS 20000
#define RACE_SB_ROUNDS     5000
#define RACE_RESET_ROUNDS  50
#define SPIN_BEFORE_YIELD  64u
#define RACE_TIMEOUT_MS    60000u

static int g_checks = 0;
static int g_fails = 0;

static void pass_check(void)
{
    g_checks++;
}

static void fail_ul(const char *tag, ULONG got, ULONG want)
{
    g_checks++;
    g_fails++;
    printf("FAIL %s: got %lu want %lu\n",
           tag, (unsigned long)got, (unsigned long)want);
    fflush(stdout);
}

static void fail_hr(const char *tag, HRESULT got, HRESULT want)
{
    g_checks++;
    g_fails++;
    printf("FAIL %s: got hr=0x%08lx want hr=0x%08lx\n",
           tag, (unsigned long)(DWORD)got, (unsigned long)(DWORD)want);
    fflush(stdout);
}

static void fail_msg(const char *tag, const char *got, const char *want)
{
    g_checks++;
    g_fails++;
    printf("FAIL %s: got %s want %s\n", tag, got, want);
    fflush(stdout);
}

static const GUID k_iid_iunknown = {
    0x00000000, 0x0000, 0x0000, { 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46 }
};

static ULONG obj_refcount(IUnknown *unk)
{
    IUnknown_AddRef(unk);
    return IUnknown_Release(unk);
}

static ULONG dev_refcount(IDirect3DDevice9 *dev)
{
    IDirect3DDevice9_AddRef(dev);
    return IDirect3DDevice9_Release(dev);
}

static void check_refcount(const char *tag, ULONG got, ULONG want)
{
    if (got != want)
        fail_ul(tag, got, want);
    else
        pass_check();
}

static void release_tex_range(IDirect3DTexture9 **texs, int from, int to)
{
    int i;
    for (i = from; i < to; i++) {
        if (texs[i]) {
            IDirect3DTexture9_Release(texs[i]);
            texs[i] = NULL;
        }
    }
}

/* ============================================================================
 * Two-thread interlocked barrier and worker for race cases
 * ============================================================================ */

typedef enum ReleaseKind {
    REL_TEX = 0,
    REL_SURF = 1
} ReleaseKind;

typedef struct RaceSync {
    volatile LONG go;       /* monotonic round 1..N to run, -1 to stop */
    volatile LONG arrive;   /* per-round 2-thread arrival counter */
    volatile LONG done;     /* monotonic round completed by worker */
    volatile LONG abort;    /* non-zero on timeout/abort */
    ReleaseKind kind;
    IDirect3DTexture9 *tex;
    IDirect3DSurface9 *surf;
} RaceSync;

static int spin_wait_ge(volatile LONG *var, LONG min_val, volatile LONG *abort_flag,
                        DWORD timeout_ms)
{
    DWORD start = GetTickCount();
    unsigned spins = 0;

    while (InterlockedCompareExchange(var, 0, 0) < min_val) {
        if (abort_flag && InterlockedCompareExchange(abort_flag, 0, 0) != 0)
            return 0;
        if (spins < SPIN_BEFORE_YIELD) {
            spins++;
            YieldProcessor();
        } else {
            YieldProcessor();
            SwitchToThread();
            if ((DWORD)(GetTickCount() - start) >= timeout_ms)
                return 0;
        }
    }
    return 1;
}

static LONG spin_wait_neq(volatile LONG *var, LONG old_val, volatile LONG *abort_flag,
                          DWORD timeout_ms)
{
    DWORD start = GetTickCount();
    unsigned spins = 0;

    for (;;) {
        LONG v = InterlockedCompareExchange(var, 0, 0);
        if (v != old_val)
            return v;
        if (abort_flag && InterlockedCompareExchange(abort_flag, 0, 0) != 0)
            return -1;
        if (spins < SPIN_BEFORE_YIELD) {
            spins++;
            YieldProcessor();
        } else {
            YieldProcessor();
            SwitchToThread();
            if ((DWORD)(GetTickCount() - start) >= timeout_ms)
                return -2;
        }
    }
}

static DWORD WINAPI race_worker(LPVOID arg)
{
    RaceSync *s = (RaceSync *)arg;
    LONG last_round = 0;

    for (;;) {
        LONG r = spin_wait_neq(&s->go, last_round, &s->abort, RACE_TIMEOUT_MS);
        IDirect3DTexture9 *tex;
        IDirect3DSurface9 *surf;

        if (r <= 0) {
            if (r == -2)
                InterlockedExchange(&s->abort, 1);
            break;
        }

        tex = s->tex;
        surf = s->surf;

        InterlockedIncrement(&s->arrive);
        if (!spin_wait_ge(&s->arrive, 2, &s->abort, RACE_TIMEOUT_MS)) {
            InterlockedExchange(&s->abort, 1);
            break;
        }
        if (InterlockedCompareExchange(&s->abort, 0, 0) != 0)
            break;

        if (s->kind == REL_TEX)
            IDirect3DTexture9_Release(tex);
        else
            IDirect3DSurface9_Release(surf);

        last_round = r;
        InterlockedExchange(&s->done, r);
    }
    return 0;
}

static int start_worker(ReleaseKind kind, RaceSync **out_sync, HANDLE *out_thread,
                        const char *tag)
{
    RaceSync *s = (RaceSync *)calloc(1, sizeof(*s));
    HANDLE th;

    *out_sync = NULL;
    *out_thread = NULL;
    if (!s) {
        fail_msg(tag, "oom", "RaceSync");
        return 0;
    }
    s->kind = kind;
    th = CreateThread(NULL, 0, race_worker, s, 0, NULL);
    if (!th) {
        free(s);
        fail_msg(tag, "NULL", "CreateThread");
        return 0;
    }
    *out_sync = s;
    *out_thread = th;
    return 1;
}

static void stop_worker(RaceSync *s, HANDLE thread, const char *tag, int *aborted)
{
    DWORD wr;

    if (!thread) {
        free(s);
        return;
    }
    InterlockedExchange(&s->go, -1);
    wr = WaitForSingleObject(thread, *aborted ? 1000 : RACE_TIMEOUT_MS);
    if (wr == WAIT_OBJECT_0) {
        CloseHandle(thread);
        free(s);
    } else {
        if (!*aborted) {
            fail_msg(tag, "timeout", "worker_exit");
            *aborted = 1;
        }
        /* Leave RaceSync allocated if the worker is wedged so it never reads freed memory. */
    }
}

static int race_kick_and_arrive(RaceSync *s, LONG round, const char *tag)
{
    InterlockedExchange(&s->arrive, 0);
    InterlockedExchange(&s->go, round);
    InterlockedIncrement(&s->arrive);
    if (!spin_wait_ge(&s->arrive, 2, &s->abort, RACE_TIMEOUT_MS)) {
        InterlockedExchange(&s->abort, 1);
        InterlockedExchange(&s->go, -1);
        fail_msg(tag, "timeout", "worker_arrive");
        return 0;
    }
    return 1;
}

static int race_wait_done(RaceSync *s, LONG round, const char *tag)
{
    if (!spin_wait_ge(&s->done, round, &s->abort, RACE_TIMEOUT_MS)) {
        InterlockedExchange(&s->abort, 1);
        InterlockedExchange(&s->go, -1);
        fail_msg(tag, "timeout", "worker_done");
        return 0;
    }
    return 1;
}

/* ============================================================================
 * Case 1: level_addref, level_qi
 * ============================================================================ */

static void case_level_ref(IDirect3DDevice9 *dev, int use_qi)
{
    const char *name = use_qi ? "level_qi" : "level_addref";
    ULONG base = dev_refcount(dev);
    IDirect3DTexture9 *tex = NULL;
    IDirect3DSurface9 *level = NULL;
    HRESULT hr;

    hr = IDirect3DDevice9_CreateTexture(dev, DIM, DIM, 1, D3DUSAGE_RENDERTARGET,
                                        D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &tex, NULL);
    if (FAILED(hr) || !tex) {
        fail_hr(name, FAILED(hr) ? hr : E_FAIL, D3D_OK);
        return;
    }
    hr = IDirect3DTexture9_GetSurfaceLevel(tex, 0, &level);
    if (FAILED(hr) || !level) {
        fail_hr(name, FAILED(hr) ? hr : E_FAIL, D3D_OK);
        IDirect3DTexture9_Release(tex);
        return;
    }
    hr = IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)tex);
    if (FAILED(hr)) {
        fail_hr(name, hr, D3D_OK);
        IDirect3DSurface9_Release(level);
        IDirect3DTexture9_Release(tex);
        return;
    }

    IDirect3DTexture9_Release(tex);
    IDirect3DSurface9_Release(level);

    if (use_qi) {
        IDirect3DSurface9 *qi = NULL;
        hr = IDirect3DSurface9_QueryInterface(level, &IID_IDirect3DSurface9, (void **)&qi);
        if (FAILED(hr) || !qi) {
            fail_hr(name, FAILED(hr) ? hr : E_FAIL, D3D_OK);
            IDirect3DDevice9_SetTexture(dev, 0, NULL);
            return;
        }
        IDirect3DSurface9_Release(qi);
    } else {
        IDirect3DSurface9_AddRef(level);
        IDirect3DSurface9_Release(level);
    }

    hr = IDirect3DDevice9_SetTexture(dev, 0, NULL);
    if (FAILED(hr)) {
        fail_hr(name, hr, D3D_OK);
        return;
    }

    check_refcount(name, dev_refcount(dev), base);
}

/* ============================================================================
 * Case 2: level_rt
 * ============================================================================ */

static void case_level_rt(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    IDirect3DSurface9 *orig_bb = NULL;
    IDirect3DTexture9 *tex = NULL;
    IDirect3DSurface9 *level = NULL;
    HRESULT hr;

    hr = IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &orig_bb);
    if (FAILED(hr) || !orig_bb) {
        fail_hr("level_rt", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        return;
    }
    hr = IDirect3DDevice9_CreateTexture(dev, DIM, DIM, 1, D3DUSAGE_RENDERTARGET,
                                        D3DFMT_X8R8G8B8, D3DPOOL_DEFAULT, &tex, NULL);
    if (FAILED(hr) || !tex) {
        fail_hr("level_rt", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        IDirect3DSurface9_Release(orig_bb);
        return;
    }
    hr = IDirect3DTexture9_GetSurfaceLevel(tex, 0, &level);
    if (FAILED(hr) || !level) {
        fail_hr("level_rt", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        IDirect3DTexture9_Release(tex);
        IDirect3DSurface9_Release(orig_bb);
        return;
    }
    hr = IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)tex);
    if (FAILED(hr)) {
        fail_hr("level_rt", hr, D3D_OK);
        IDirect3DSurface9_Release(level);
        IDirect3DTexture9_Release(tex);
        IDirect3DSurface9_Release(orig_bb);
        return;
    }

    IDirect3DTexture9_Release(tex);
    IDirect3DSurface9_Release(level);

    hr = IDirect3DDevice9_SetRenderTarget(dev, 0, level);
    if (FAILED(hr)) {
        fail_hr("level_rt", hr, D3D_OK);
        IDirect3DDevice9_SetTexture(dev, 0, NULL);
        IDirect3DSurface9_Release(orig_bb);
        return;
    }
    hr = IDirect3DDevice9_SetRenderTarget(dev, 0, orig_bb);
    if (FAILED(hr)) {
        fail_hr("level_rt", hr, D3D_OK);
        IDirect3DDevice9_SetTexture(dev, 0, NULL);
        IDirect3DSurface9_Release(orig_bb);
        return;
    }
    hr = IDirect3DDevice9_SetTexture(dev, 0, NULL);
    IDirect3DSurface9_Release(orig_bb);
    if (FAILED(hr)) {
        fail_hr("level_rt", hr, D3D_OK);
        return;
    }

    check_refcount("level_rt", dev_refcount(dev), base);
}

/* ============================================================================
 * Case 3: qi_level_held
 * ============================================================================ */

static void case_qi_level_held(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    IDirect3DTexture9 *tex = NULL;
    IDirect3DSurface9 *level = NULL;
    IDirect3DSurface9 *surf = NULL;
    IDirect3DResource9 *res = NULL;
    IUnknown *unk = NULL;
    IDirect3DSurface9 *from_unk = NULL;
    ULONG before_unk;
    HRESULT hr;

    hr = IDirect3DDevice9_CreateTexture(dev, DIM, DIM, 1, 0,
                                        D3DFMT_X8R8G8B8, D3DPOOL_MANAGED, &tex, NULL);
    if (FAILED(hr) || !tex) {
        fail_hr("qi_level_held_create", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        return;
    }
    check_refcount("qi_level_held_tex", obj_refcount((IUnknown *)tex), 1);

    hr = IDirect3DTexture9_GetSurfaceLevel(tex, 0, &level);
    if (FAILED(hr) || !level) {
        fail_hr("qi_level_held_level", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_level_held_get", obj_refcount((IUnknown *)tex), 2);

    hr = IDirect3DSurface9_QueryInterface(level, &IID_IDirect3DSurface9, (void **)&surf);
    if (FAILED(hr) || !surf) {
        fail_hr("qi_level_held_qi_surf", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_level_held_qi_surf", obj_refcount((IUnknown *)tex), 3);
    IDirect3DSurface9_Release(surf);
    surf = NULL;
    check_refcount("qi_level_held_rel_surf", obj_refcount((IUnknown *)tex), 2);

    hr = IDirect3DSurface9_QueryInterface(level, &IID_IDirect3DResource9, (void **)&res);
    if (FAILED(hr) || !res) {
        fail_hr("qi_level_held_qi_res", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_level_held_qi_res", obj_refcount((IUnknown *)tex), 3);
    IDirect3DResource9_Release(res);
    res = NULL;
    check_refcount("qi_level_held_rel_res", obj_refcount((IUnknown *)tex), 2);

    hr = IDirect3DSurface9_QueryInterface(level, &k_iid_iunknown, (void **)&unk);
    if (FAILED(hr) || !unk) {
        fail_hr("qi_level_held_qi_unk", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    before_unk = obj_refcount((IUnknown *)tex);
    hr = IUnknown_QueryInterface(unk, &IID_IDirect3DSurface9, (void **)&from_unk);
    if (FAILED(hr) || !from_unk) {
        fail_hr("qi_level_held_unk_surf", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_level_held_unk_surf", obj_refcount((IUnknown *)tex), before_unk + 1);
    IDirect3DSurface9_Release(from_unk);
    from_unk = NULL;
    check_refcount("qi_level_held_unk_rel_surf", obj_refcount((IUnknown *)tex), before_unk);
    IUnknown_Release(unk);
    unk = NULL;
    check_refcount("qi_level_held_unk_rel", obj_refcount((IUnknown *)tex), 2);

cleanup:
    if (from_unk)
        IDirect3DSurface9_Release(from_unk);
    if (unk)
        IUnknown_Release(unk);
    if (res)
        IDirect3DResource9_Release(res);
    if (surf)
        IDirect3DSurface9_Release(surf);
    if (level)
        IDirect3DSurface9_Release(level);
    if (tex)
        IDirect3DTexture9_Release(tex);
    check_refcount("qi_level_held", dev_refcount(dev), base);
}

/* ============================================================================
 * Case 4: qi_cube_face, qi_volume_level
 * ============================================================================ */

static void case_qi_cube_face(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    IDirect3DCubeTexture9 *cube = NULL;
    IDirect3DSurface9 *face = NULL;
    IDirect3DSurface9 *surf = NULL;
    HRESULT hr;

    hr = IDirect3DDevice9_CreateCubeTexture(dev, DIM, 1, 0,
                                            D3DFMT_X8R8G8B8, D3DPOOL_MANAGED, &cube, NULL);
    if (FAILED(hr) || !cube) {
        printf("SKIP qi_cube_face: CreateCubeTexture hr=0x%08lx\n",
               (unsigned long)(DWORD)(FAILED(hr) ? hr : E_FAIL));
        fflush(stdout);
        return;
    }
    check_refcount("qi_cube_face_tex", obj_refcount((IUnknown *)cube), 1);

    hr = IDirect3DCubeTexture9_GetCubeMapSurface(cube, D3DCUBEMAP_FACE_POSITIVE_X, 0, &face);
    if (FAILED(hr) || !face) {
        fail_hr("qi_cube_face_get", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_cube_face_get", obj_refcount((IUnknown *)cube), 2);

    hr = IDirect3DSurface9_QueryInterface(face, &IID_IDirect3DSurface9, (void **)&surf);
    if (FAILED(hr) || !surf) {
        fail_hr("qi_cube_face_qi", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_cube_face_qi", obj_refcount((IUnknown *)cube), 3);
    IDirect3DSurface9_Release(surf);
    surf = NULL;
    check_refcount("qi_cube_face_rel", obj_refcount((IUnknown *)cube), 2);

cleanup:
    if (surf)
        IDirect3DSurface9_Release(surf);
    if (face)
        IDirect3DSurface9_Release(face);
    if (cube)
        IDirect3DCubeTexture9_Release(cube);
    check_refcount("qi_cube_face", dev_refcount(dev), base);
}

static void case_qi_volume_level(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    IDirect3DVolumeTexture9 *voltex = NULL;
    IDirect3DVolume9 *vol = NULL;
    IDirect3DVolume9 *qi = NULL;
    HRESULT hr;

    hr = IDirect3DDevice9_CreateVolumeTexture(dev, 4, 4, 4, 1, 0,
                                              D3DFMT_X8R8G8B8, D3DPOOL_MANAGED, &voltex, NULL);
    if (FAILED(hr) || !voltex) {
        printf("SKIP qi_volume_level: CreateVolumeTexture hr=0x%08lx\n",
               (unsigned long)(DWORD)(FAILED(hr) ? hr : E_FAIL));
        fflush(stdout);
        return;
    }
    check_refcount("qi_volume_level_tex", obj_refcount((IUnknown *)voltex), 1);

    hr = IDirect3DVolumeTexture9_GetVolumeLevel(voltex, 0, &vol);
    if (FAILED(hr) || !vol) {
        fail_hr("qi_volume_level_get", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_volume_level_get", obj_refcount((IUnknown *)voltex), 2);

    hr = IDirect3DVolume9_QueryInterface(vol, &IID_IDirect3DVolume9, (void **)&qi);
    if (FAILED(hr) || !qi) {
        fail_hr("qi_volume_level_qi", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        goto cleanup;
    }
    check_refcount("qi_volume_level_qi", obj_refcount((IUnknown *)voltex), 3);
    IDirect3DVolume9_Release(qi);
    qi = NULL;
    check_refcount("qi_volume_level_rel", obj_refcount((IUnknown *)voltex), 2);

cleanup:
    if (qi)
        IDirect3DVolume9_Release(qi);
    if (vol)
        IDirect3DVolume9_Release(vol);
    if (voltex)
        IDirect3DVolumeTexture9_Release(voltex);
    check_refcount("qi_volume_level", dev_refcount(dev), base);
}

/* ============================================================================
 * Case 5: qi_backbuffer, qi_swapchain
 * ============================================================================ */

static void case_qi_backbuffer(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    IDirect3DSurface9 *bb = NULL;
    IDirect3DSurface9 *qi = NULL;
    HRESULT hr;

    hr = IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
    if (FAILED(hr) || !bb) {
        fail_hr("qi_backbuffer_get", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        return;
    }
    check_refcount("qi_backbuffer_get", obj_refcount((IUnknown *)bb), 1);

    hr = IDirect3DSurface9_QueryInterface(bb, &IID_IDirect3DSurface9, (void **)&qi);
    if (FAILED(hr) || !qi) {
        fail_hr("qi_backbuffer_qi", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        IDirect3DSurface9_Release(bb);
        check_refcount("qi_backbuffer", dev_refcount(dev), base);
        return;
    }
    check_refcount("qi_backbuffer_qi", obj_refcount((IUnknown *)bb), 2);
    IDirect3DSurface9_Release(qi);
    check_refcount("qi_backbuffer_rel1", obj_refcount((IUnknown *)bb), 1);
    check_refcount("qi_backbuffer_rel0", IDirect3DSurface9_Release(bb), 0);
    check_refcount("qi_backbuffer", dev_refcount(dev), base);
}

static void case_qi_swapchain(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    IDirect3DSwapChain9 *sc = NULL;
    IDirect3DSwapChain9 *qi = NULL;
    HRESULT hr;

    hr = IDirect3DDevice9_GetSwapChain(dev, 0, &sc);
    if (FAILED(hr) || !sc) {
        fail_hr("qi_swapchain_get", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        return;
    }
    check_refcount("qi_swapchain_get", obj_refcount((IUnknown *)sc), 1);

    hr = IDirect3DSwapChain9_QueryInterface(sc, &IID_IDirect3DSwapChain9, (void **)&qi);
    if (FAILED(hr) || !qi) {
        fail_hr("qi_swapchain_qi", FAILED(hr) ? hr : E_FAIL, D3D_OK);
        IDirect3DSwapChain9_Release(sc);
        check_refcount("qi_swapchain", dev_refcount(dev), base);
        return;
    }
    check_refcount("qi_swapchain_qi", obj_refcount((IUnknown *)sc), 2);
    IDirect3DSwapChain9_Release(qi);
    check_refcount("qi_swapchain_rel1", obj_refcount((IUnknown *)sc), 1);
    check_refcount("qi_swapchain_rel0", IDirect3DSwapChain9_Release(sc), 0);
    check_refcount("qi_swapchain", dev_refcount(dev), base);
}

/* ============================================================================
 * Case 6: race_unbind
 * ============================================================================ */

static void case_race_unbind(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    ULONG after;
    RaceSync *sync = NULL;
    HANDLE thread = NULL;
    IDirect3DTexture9 *texs[RACE_BATCH];
    int done_rounds = 0;
    int aborted = 0;

    if (!start_worker(REL_TEX, &sync, &thread, "race_unbind_thread")) {
        after = dev_refcount(dev);
        printf("INFO race_unbind: rounds=0 diff=%+ld (got=%lu base=%lu)\n",
               (long)after - (long)base, (unsigned long)after, (unsigned long)base);
        fflush(stdout);
        return;
    }

    while (done_rounds < RACE_UNBIND_ROUNDS && !aborted) {
        int batch = RACE_UNBIND_ROUNDS - done_rounds;
        int i;

        if (batch > RACE_BATCH)
            batch = RACE_BATCH;
        memset(texs, 0, sizeof(texs));

        for (i = 0; i < batch; i++) {
            HRESULT hr = IDirect3DDevice9_CreateTexture(
                dev, 4, 4, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_MANAGED, &texs[i], NULL);
            if (FAILED(hr) || !texs[i]) {
                release_tex_range(texs, 0, i);
                fail_hr("race_unbind_create", FAILED(hr) ? hr : E_FAIL, D3D_OK);
                aborted = 1;
                break;
            }
        }
        if (aborted)
            break;

        for (i = 0; i < batch; i++) {
            LONG round = (LONG)(done_rounds + 1);
            HRESULT hr;

            hr = IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)texs[i]);
            if (FAILED(hr)) {
                release_tex_range(texs, i, batch);
                fail_hr("race_unbind_set", hr, D3D_OK);
                aborted = 1;
                break;
            }

            sync->tex = texs[i];
            texs[i] = NULL;
            if (!race_kick_and_arrive(sync, round, "race_unbind_arrive")) {
                IDirect3DDevice9_SetTexture(dev, 0, NULL);
                release_tex_range(texs, i + 1, batch);
                aborted = 1;
                break;
            }

            hr = IDirect3DDevice9_SetTexture(dev, 0, NULL);

            if (!race_wait_done(sync, round, "race_unbind_done")) {
                release_tex_range(texs, i + 1, batch);
                aborted = 1;
                break;
            }
            if (FAILED(hr)) {
                release_tex_range(texs, i + 1, batch);
                fail_hr("race_unbind_unset", hr, D3D_OK);
                aborted = 1;
                break;
            }
            done_rounds++;
        }
    }

    stop_worker(sync, thread, "race_unbind_exit", &aborted);

    after = dev_refcount(dev);
    printf("INFO race_unbind: rounds=%d diff=%+ld (got=%lu base=%lu)\n",
           done_rounds, (long)after - (long)base,
           (unsigned long)after, (unsigned long)base);
    fflush(stdout);

    if (!aborted)
        check_refcount("race_unbind", after, base);
}

/* ============================================================================
 * Case 7: race_stateblock
 * ============================================================================ */

static void case_race_stateblock(IDirect3DDevice9 *dev)
{
    ULONG base = dev_refcount(dev);
    ULONG after;
    RaceSync *sync = NULL;
    HANDLE thread = NULL;
    IDirect3DTexture9 *texs[RACE_BATCH];
    int done_rounds = 0;
    int aborted = 0;

    if (!start_worker(REL_TEX, &sync, &thread, "race_stateblock_thread")) {
        after = dev_refcount(dev);
        printf("INFO race_stateblock: rounds=0 diff=%+ld (got=%lu base=%lu)\n",
               (long)after - (long)base, (unsigned long)after, (unsigned long)base);
        fflush(stdout);
        return;
    }

    while (done_rounds < RACE_SB_ROUNDS && !aborted) {
        int batch = RACE_SB_ROUNDS - done_rounds;
        int i;

        if (batch > RACE_BATCH)
            batch = RACE_BATCH;
        memset(texs, 0, sizeof(texs));

        for (i = 0; i < batch; i++) {
            HRESULT hr = IDirect3DDevice9_CreateTexture(
                dev, 4, 4, 1, 0, D3DFMT_X8R8G8B8, D3DPOOL_MANAGED, &texs[i], NULL);
            if (FAILED(hr) || !texs[i]) {
                release_tex_range(texs, 0, i);
                fail_hr("race_stateblock_create", FAILED(hr) ? hr : E_FAIL, D3D_OK);
                aborted = 1;
                break;
            }
        }
        if (aborted)
            break;

        for (i = 0; i < batch; i++) {
            IDirect3DStateBlock9 *sb = NULL;
            LONG round = (LONG)(done_rounds + 1);
            HRESULT hr;

            hr = IDirect3DDevice9_BeginStateBlock(dev);
            if (FAILED(hr)) {
                release_tex_range(texs, i, batch);
                fail_hr("race_stateblock_begin", hr, D3D_OK);
                aborted = 1;
                break;
            }
            hr = IDirect3DDevice9_SetTexture(dev, 0, (IDirect3DBaseTexture9 *)texs[i]);
            if (FAILED(hr)) {
                IDirect3DStateBlock9 *discard = NULL;
                IDirect3DDevice9_EndStateBlock(dev, &discard);
                if (discard)
                    IDirect3DStateBlock9_Release(discard);
                release_tex_range(texs, i, batch);
                fail_hr("race_stateblock_set", hr, D3D_OK);
                aborted = 1;
                break;
            }
            hr = IDirect3DDevice9_EndStateBlock(dev, &sb);
            if (FAILED(hr) || !sb) {
                release_tex_range(texs, i, batch);
                fail_hr("race_stateblock_end", FAILED(hr) ? hr : E_FAIL, D3D_OK);
                aborted = 1;
                break;
            }
            hr = IDirect3DDevice9_SetTexture(dev, 0, NULL);
            if (FAILED(hr)) {
                IDirect3DStateBlock9_Release(sb);
                release_tex_range(texs, i, batch);
                fail_hr("race_stateblock_unset", hr, D3D_OK);
                aborted = 1;
                break;
            }

            sync->tex = texs[i];
            texs[i] = NULL;
            if (!race_kick_and_arrive(sync, round, "race_stateblock_arrive")) {
                IDirect3DStateBlock9_Release(sb);
                release_tex_range(texs, i + 1, batch);
                aborted = 1;
                break;
            }

            IDirect3DStateBlock9_Release(sb);

            if (!race_wait_done(sync, round, "race_stateblock_done")) {
                release_tex_range(texs, i + 1, batch);
                aborted = 1;
                break;
            }
            done_rounds++;
        }
    }

    stop_worker(sync, thread, "race_stateblock_exit", &aborted);

    after = dev_refcount(dev);
    printf("INFO race_stateblock: rounds=%d diff=%+ld (got=%lu base=%lu)\n",
           done_rounds, (long)after - (long)base,
           (unsigned long)after, (unsigned long)base);
    fflush(stdout);

    if (!aborted)
        check_refcount("race_stateblock", after, base);
}

/* ============================================================================
 * Case 8: race_reset
 * ============================================================================ */

static void case_race_reset(IDirect3DDevice9 *dev, const D3DPRESENT_PARAMETERS *orig_pp)
{
    ULONG base = dev_refcount(dev);
    ULONG after;
    RaceSync *sync = NULL;
    HANDLE thread = NULL;
    int done_rounds = 0;
    int retries = 0;
    int aborted = 0;

    if (!start_worker(REL_SURF, &sync, &thread, "race_reset_thread")) {
        after = dev_refcount(dev);
        printf("INFO race_reset: rounds=0 diff=%+ld (got=%lu base=%lu retries=0)\n",
               (long)after - (long)base, (unsigned long)after, (unsigned long)base);
        fflush(stdout);
        return;
    }

    while (done_rounds < RACE_RESET_ROUNDS && !aborted) {
        IDirect3DSurface9 *bb = NULL;
        D3DPRESENT_PARAMETERS cur_pp;
        LONG round = (LONG)(done_rounds + 1);
        HRESULT hr;

        hr = IDirect3DDevice9_GetBackBuffer(dev, 0, 0, D3DBACKBUFFER_TYPE_MONO, &bb);
        if (FAILED(hr) || !bb) {
            fail_hr("race_reset_getbb", FAILED(hr) ? hr : E_FAIL, D3D_OK);
            aborted = 1;
            break;
        }

        sync->surf = bb;
        if (!race_kick_and_arrive(sync, round, "race_reset_arrive")) {
            aborted = 1;
            break;
        }

        cur_pp = *orig_pp;
        hr = IDirect3DDevice9_Reset(dev, &cur_pp);

        if (!race_wait_done(sync, round, "race_reset_done")) {
            aborted = 1;
            break;
        }

        if (hr == D3DERR_INVALIDCALL) {
            retries++;
            cur_pp = *orig_pp;
            hr = IDirect3DDevice9_Reset(dev, &cur_pp);
            if (FAILED(hr)) {
                fail_hr("race_reset_retry", hr, D3D_OK);
                aborted = 1;
                break;
            }
        } else if (FAILED(hr)) {
            fail_hr("race_reset_reset", hr, D3D_OK);
            aborted = 1;
            break;
        }
        done_rounds++;
    }

    stop_worker(sync, thread, "race_reset_exit", &aborted);

    after = dev_refcount(dev);
    printf("INFO race_reset: rounds=%d diff=%+ld (got=%lu base=%lu retries=%d)\n",
           done_rounds, (long)after - (long)base,
           (unsigned long)after, (unsigned long)base, retries);
    fflush(stdout);

    if (!aborted)
        check_refcount("race_reset", after, base);
}

static int wanted(int argc, char **argv, const char *name)
{
    int i;
    for (i = 1; i < argc; i++)
        if (!strcmp(argv[i], name))
            return 1;
    return argc < 2;
}

int main(int argc, char **argv)
{
    IDirect3D9 *d3d;
    IDirect3DDevice9 *dev = NULL;
    D3DPRESENT_PARAMETERS orig_pp, pp;
    HWND hwnd;
    HRESULT hr;
    ULONG final_ref;

    d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (!d3d)
        return 2;

    hwnd = CreateWindowA("static", "d3d9release", WS_OVERLAPPEDWINDOW, 0, 0, DIM, DIM,
                         NULL, NULL, NULL, NULL);
    memset(&orig_pp, 0, sizeof(orig_pp));
    orig_pp.Windowed = TRUE;
    orig_pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    orig_pp.BackBufferWidth = DIM;
    orig_pp.BackBufferHeight = DIM;
    orig_pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    orig_pp.hDeviceWindow = hwnd;

    pp = orig_pp;
    hr = IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, hwnd,
                                 D3DCREATE_HARDWARE_VERTEXPROCESSING | D3DCREATE_MULTITHREADED,
                                 &pp, &dev);
    if (FAILED(hr)) {
        pp = orig_pp;
        hr = IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, hwnd,
                                     D3DCREATE_SOFTWARE_VERTEXPROCESSING | D3DCREATE_MULTITHREADED,
                                     &pp, &dev);
    }
    if (FAILED(hr) || !dev) {
        IDirect3D9_Release(d3d);
        if (hwnd)
            DestroyWindow(hwnd);
        return 3;
    }

    printf("D3D9: %s\n", GetModuleHandleA("vmmate_d3d.dll") ? "vmmate" : "other");
    fflush(stdout);

    if (wanted(argc, argv, "level_addref"))
        case_level_ref(dev, 0);
    if (wanted(argc, argv, "level_qi"))
        case_level_ref(dev, 1);
    if (wanted(argc, argv, "level_rt"))
        case_level_rt(dev);
    if (wanted(argc, argv, "qi_level_held"))
        case_qi_level_held(dev);
    if (wanted(argc, argv, "qi_cube_face"))
        case_qi_cube_face(dev);
    if (wanted(argc, argv, "qi_volume_level"))
        case_qi_volume_level(dev);
    if (wanted(argc, argv, "qi_backbuffer"))
        case_qi_backbuffer(dev);
    if (wanted(argc, argv, "qi_swapchain"))
        case_qi_swapchain(dev);
    if (wanted(argc, argv, "race_unbind"))
        case_race_unbind(dev);
    if (wanted(argc, argv, "race_stateblock"))
        case_race_stateblock(dev);
    if (wanted(argc, argv, "race_reset"))
        case_race_reset(dev, &orig_pp);

    final_ref = IDirect3DDevice9_Release(dev);
    printf("INFO last: final_release=%lu\n", (unsigned long)final_ref);
    fflush(stdout);
    check_refcount("last", final_ref, 0);

    IDirect3D9_Release(d3d);
    if (hwnd)
        DestroyWindow(hwnd);

    printf("d3d9release: %d checks, %d failed\n", g_checks, g_fails);
    fflush(stdout);
    return g_fails == 0 ? 0 : 1;
}
