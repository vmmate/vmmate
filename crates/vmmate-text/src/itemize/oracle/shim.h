/* Minimal Win32 shim to compile Wine's uniscribe itemize/bidi/break code natively as a test oracle. */
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <stddef.h>

typedef unsigned short WCHAR;
typedef unsigned short WORD;
typedef unsigned int DWORD;
typedef unsigned char BYTE;
typedef int BOOL;
typedef int INT;
typedef unsigned int UINT;
typedef unsigned int ULONG;
typedef int LONG;
typedef int HRESULT;
typedef DWORD LCID;
typedef ULONG OPENTYPE_TAG;
typedef size_t SIZE_T;
#define TRUE 1
#define FALSE 0
#define S_OK 0
#define S_FALSE 1
#define E_INVALIDARG ((HRESULT)0x80070057)
#define E_OUTOFMEMORY ((HRESULT)0x8007000E)
#define E_FAIL ((HRESULT)0x80004005)
#define WINAPI
#define __cdecl
#define LF_FACESIZE 32
#define ARRAY_SIZE(a) (sizeof(a)/sizeof((a)[0]))
#define TRACE(...) do{}while(0)
#define WARN(...) do{}while(0)
#define FIXME(...) do{}while(0)
#define ERR(...) do{}while(0)
#define TRACE_ON(x) 0
#define WINE_DEFAULT_DEBUG_CHANNEL(x)
#define debugstr_wn(a,b) ""
#define IS_SURROGATE_PAIR(high,low) (((high) & 0xfc00) == 0xd800 && ((low) & 0xfc00) == 0xdc00)
#define CT_CTYPE1 1
#define CT_CTYPE2 2
#define C1_DIGIT 0x4
#define C1_PUNCT 0x10
#define C1_CNTRL 0x20
#define C2_ARABICNUMBER 6
#define SCRIPT_UNDEFINED 0
#define SIC_COMPLEX 1
#define SIC_ASCIIDIGIT 2
#define SIC_NEUTRAL 4

static const WCHAR *my_wcschr(const WCHAR *s, WCHAR c) { for (;; s++) { if (*s == c) return s; if (!*s) return NULL; } }
#define wcschr my_wcschr

#define LANG_NEUTRAL 0x00
#define LANG_ARABIC 0x01
#define LANG_ARMENIAN 0x2b
#define LANG_BENGALI 0x45
#define LANG_DIVEHI 0x65
#define LANG_ENGLISH 0x09
#define LANG_FARSI 0x29
#define LANG_PERSIAN 0x29
#define LANG_GEORGIAN 0x37
#define LANG_GREEK 0x08
#define LANG_GUJARATI 0x47
#define LANG_HEBREW 0x0d
#define LANG_HINDI 0x39
#define LANG_KANNADA 0x4b
#define LANG_KOREAN 0x12
#define LANG_LAO 0x54
#define LANG_MALAYALAM 0x4c
#define LANG_MONGOLIAN 0x50
#define LANG_ORIYA 0x48
#define LANG_PUNJABI 0x46
#define LANG_RUSSIAN 0x19
#define LANG_SINHALESE 0x5b
#define LANG_SYRIAC 0x5a
#define LANG_TAMIL 0x49
#define LANG_TELUGU 0x4a
#define LANG_THAI 0x1e
#define LANG_TIBETAN 0x51
#define LANG_VIETNAMESE 0x2a
#define ANSI_CHARSET 0
#define DEFAULT_CHARSET 1
#define ARABIC_CHARSET 178
#define GREEK_CHARSET 161
#define HEBREW_CHARSET 177
#define RUSSIAN_CHARSET 204
#define THAI_CHARSET 222
#define VIETNAMESE_CHARSET 163

typedef struct tag_SCRIPT_CONTROL {
  DWORD uDefaultLanguage:16; DWORD fContextDigits:1; DWORD fInvertPreBoundDir:1; DWORD fInvertPostBoundDir:1;
  DWORD fLinkStringBefore:1; DWORD fLinkStringAfter:1; DWORD fNeutralOverride:1; DWORD fNumericOverride:1;
  DWORD fLegacyBidiClass:1; DWORD fMergeNeutralItems:1; DWORD fUseStandardBidi:1; DWORD fReserved:6;
} SCRIPT_CONTROL;
typedef struct {
  DWORD langid:16; DWORD fNumeric:1; DWORD fComplex:1; DWORD fNeedsWordBreaking:1; DWORD fNeedsCaretInfo:1;
  DWORD bCharSet:8; DWORD fControl:1; DWORD fPrivateUseArea:1; DWORD fNeedsCharacterJustify:1; DWORD fInvalidGlyph:1;
  DWORD fInvalidLogAttr:1; DWORD fCDM:1; DWORD fAmbiguousCharSet:1; DWORD fClusterSizeVaries:1; DWORD fRejectInvalid:1;
} SCRIPT_PROPERTIES;
typedef struct tag_SCRIPT_STATE {
  WORD uBidiLevel:5; WORD fOverrideDirection:1; WORD fInhibitSymSwap:1; WORD fCharShape:1; WORD fDigitSubstitute:1;
  WORD fInhibitLigate:1; WORD fDisplayZWG:1; WORD fArabicNumContext:1; WORD fGcpClusters:1; WORD fReserved:1; WORD fEngineReserved:2;
} SCRIPT_STATE;
typedef struct tag_SCRIPT_ANALYSIS {
  WORD eScript:10; WORD fRTL:1; WORD fLayoutRTL:1; WORD fLinkBefore:1; WORD fLinkAfter:1; WORD fLogicalOrder:1; WORD fNoGlyphIndex:1;
  SCRIPT_STATE s;
} SCRIPT_ANALYSIS;
typedef struct tag_SCRIPT_ITEM { int iCharPos; SCRIPT_ANALYSIS a; } SCRIPT_ITEM;
typedef struct tag_SCRIPT_LOGATTR {
  BYTE fSoftBreak:1; BYTE fWhiteSpace:1; BYTE fCharStop:1; BYTE fWordStop:1; BYTE fInvalid:1; BYTE fReserved:3;
} SCRIPT_LOGATTR;

#define MS_MAKE_TAG( _x1, _x2, _x3, _x4 ) ( ( (ULONG)_x4 << 24 ) | ( (ULONG)_x3 << 16 ) | ( (ULONG)_x2 <<  8 ) | (ULONG)_x1 )

/* mock GetStringTypeW: types come from the test input, looked up by position in the current string */
extern const WCHAR *g_str; extern WORD g_ct1[], g_ct2[];
static BOOL GetStringTypeW(DWORD type, const WCHAR *src, INT count, WORD *out)
{
    int k; for (k = 0; k < count; k++) out[k] = (type == CT_CTYPE1 ? g_ct1 : g_ct2)[src - g_str + k];
    return TRUE;
}

static inline unsigned short get_table_entry_16( const unsigned short *table, WCHAR ch )
{ return table[table[table[ch >> 8] + ((ch >> 4) & 0x0f)] + (ch & 0xf)]; }
static inline unsigned short get_table_entry_32( const unsigned short *table, UINT ch )
{ return table[table[table[table[ch >> 12] + ((ch >> 8) & 0x0f)] + ((ch >> 4) & 0x0f)] + (ch & 0xf)]; }
#define odd(x) ((x) & 1)
#define BIDI_STRONG  1
#define BIDI_WEAK    2
#define BIDI_NEUTRAL 0
static BOOL usp10_array_reserve(void **elements, SIZE_T *capacity, SIZE_T count, SIZE_T size)
{
    if (count <= *capacity) return TRUE;
    SIZE_T c = *capacity ? *capacity : 4; while (c < count) c *= 2;
    void *n = realloc(*elements, c * size); if (!n) return FALSE; *elements = n; *capacity = c; return TRUE;
}
