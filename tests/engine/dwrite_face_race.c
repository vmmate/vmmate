/* dwrite_face_race.exe (x64, i386, ARM64EC): eight threads open, measure and close DirectWrite font faces
 * of the same eight files at once. Without engine patch 0286 the host heap was damaged and the program
 * crashed within a second. Prints "face: done rounds 160000 bad 0" and exits 0 when every round finishes.
 */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <dwrite.h>
#include <stdio.h>
static IDWriteFactory *fac; static IDWriteFontFile *file[8]; static int nfile; static volatile LONG rounds, bad;
static DWORD WINAPI worker(void *arg){ int t=(int)(INT_PTR)arg,i; for(i=0;i<20000&&!bad;i++){ IDWriteFontFace *f=0; UINT16 g=1+i%50; DWRITE_GLYPH_METRICS m; IDWriteFontFile *ff=file[(i+t)%nfile];
  HRESULT hr=IDWriteFactory_CreateFontFace(fac,DWRITE_FONT_FACE_TYPE_TRUETYPE,1,&ff,0,0,&f); if(FAILED(hr)){ InterlockedIncrement(&bad); printf("face: create %08lx\n",hr); return 1; }
  hr=IDWriteFontFace_GetDesignGlyphMetrics(f,&g,1,&m,FALSE); if(FAILED(hr)) InterlockedIncrement(&bad); IDWriteFontFace_Release(f); InterlockedIncrement(&rounds);} return 0; }
int main(void){ HANDLE h[8]; int i; WCHAR p[MAX_PATH]; WIN32_FIND_DATAW fd; HANDLE s; setvbuf(stdout,0,_IONBF,0);
  if(FAILED(DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED,&IID_IDWriteFactory,(IUnknown**)&fac))) return 3;
  s=FindFirstFileW(L"C:\\windows\\fonts\\*.ttf",&fd); if(s!=INVALID_HANDLE_VALUE) do{ BOOL sup; DWRITE_FONT_FILE_TYPE ft; DWRITE_FONT_FACE_TYPE fc; UINT32 n; wsprintfW(p,L"C:\\windows\\fonts\\%s",fd.cFileName);
    if(FAILED(IDWriteFactory_CreateFontFileReference(fac,p,0,&file[nfile]))) continue; if(SUCCEEDED(IDWriteFontFile_Analyze(file[nfile],&sup,&ft,&fc,&n))&&sup&&fc==DWRITE_FONT_FACE_TYPE_TRUETYPE) nfile++; } while(nfile<8&&FindNextFileW(s,&fd));
  printf("face: files %d\n",nfile); if(!nfile) return 4; for(i=0;i<8;i++) h[i]=CreateThread(0,0,worker,(void*)(INT_PTR)i,0,0);
  i=WaitForMultipleObjects(8,h,TRUE,80000); printf("face: %s rounds %ld bad %ld\n",i?"HUNG":"done",rounds,bad); return i||bad?1:0; }
