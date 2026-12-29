#include "shim.h"
const WCHAR *g_str; WORD g_ct1[100000], g_ct2[100000];
HRESULT oracle_itemize(const WCHAR *s, int n, int max, const SCRIPT_CONTROL *c, const SCRIPT_STATE *st, SCRIPT_ITEM *it, OPENTYPE_TAG *tags, int *ni);
HRESULT WINAPI ScriptIsComplex(const WCHAR *chars, int len, DWORD flag);
HRESULT WINAPI ScriptLayout(int runs, const BYTE *level, int *vistolog, int *logtovis);
void BREAK_line(const WCHAR *chars, int count, const SCRIPT_ANALYSIS *sa, SCRIPT_LOGATTR *la);
BOOL BIDI_DetermineLevels(const WCHAR *string, unsigned int count, const SCRIPT_STATE *s, const SCRIPT_CONTROL *c, WORD *levels, WORD *overrides);
BOOL BIDI_GetStrengths(const WCHAR *string, unsigned int count, const SCRIPT_CONTROL *c, WORD *strength);

static int parse_list(char *tok, unsigned *out)
{
    int n = 0; char *p = tok;
    if (!strcmp(tok, "-")) return 0;
    while (*p) { out[n++] = strtoul(p, &p, 16); if (*p == ',') p++; }
    return n;
}

static WCHAR str[100000]; static unsigned tmp[100000];
static SCRIPT_ITEM items[100000]; static ULONG tags[100000];

int main(void)
{
    static char line[1 << 20];
    while (fgets(line, sizeof(line), stdin))
    {
        char *tok[16]; int nt = 0; char *p = strtok(line, " \n");
        while (p && nt < 16) { tok[nt++] = p; p = strtok(NULL, " \n"); }
        if (!nt) continue;
        if (!strcmp(tok[0], "I"))
        {
            SCRIPT_CONTROL c; SCRIPT_STATE s; unsigned cv, sv; int max = atoi(tok[3]), wt = atoi(tok[4]);
            int n = parse_list(tok[5], tmp), k, ni = -7; HRESULT hr;
            for (k = 0; k < n; k++) str[k] = tmp[k];
            parse_list(tok[6], tmp); for (k = 0; k < n; k++) g_ct1[k] = tmp[k];
            parse_list(tok[7], tmp); for (k = 0; k < n; k++) g_ct2[k] = tmp[k];
            g_str = str;
            if (strcmp(tok[1], "-")) { cv = strtoul(tok[1], 0, 16); memcpy(&c, &cv, 4); }
            if (strcmp(tok[2], "-")) { sv = strtoul(tok[2], 0, 16); memcpy(&s, &sv, 2); }
            memset(items, 0xab, sizeof(SCRIPT_ITEM) * max); memset(tags, 0xff, 4 * max);
            hr = oracle_itemize(str, n, max, strcmp(tok[1], "-") ? &c : NULL, strcmp(tok[2], "-") ? &s : NULL, items, wt ? tags : NULL, &ni);
            printf("%08x %d", (unsigned)hr, ni);
            { int m = 0; while (m < max && items[m].iCharPos != (int)0xabababab) m++;
            for (k = 0; k < m; k++) { WORD w[2]; memcpy(w, &items[k].a, 4); printf(" %x/%x/%x", (unsigned)items[k].iCharPos, w[0], w[1]); }
            printf(" |");
            if (wt) for (k = 0; k < m; k++) printf(" %x", tags[k]); }
            printf("\n");
        }
        else if (!strcmp(tok[0], "C"))
        {
            unsigned flag = strtoul(tok[1], 0, 16); int n = parse_list(tok[2], tmp), k;
            for (k = 0; k < n; k++) str[k] = tmp[k];
            parse_list(tok[3], tmp); for (k = 0; k < n; k++) g_ct1[k] = tmp[k];
            parse_list(tok[4], tmp); for (k = 0; k < n; k++) g_ct2[k] = tmp[k];
            g_str = str;
            printf("%08x\n", (unsigned)ScriptIsComplex(str, n, flag));
        }
        else if (!strcmp(tok[0], "L"))
        {
            static BYTE lv[100000]; static int v2l[100000], l2v[100000];
            int n = parse_list(tok[1], tmp), k;
            for (k = 0; k < n; k++) lv[k] = tmp[k];
            ScriptLayout(n, lv, v2l, l2v);
            for (k = 0; k < n; k++) printf("%s%x", k ? "," : "", v2l[k]);
            printf(" ");
            for (k = 0; k < n; k++) printf("%s%x", k ? "," : "", l2v[k]);
            printf("\n");
        }
        else if (!strcmp(tok[0], "B"))
        {
            static SCRIPT_LOGATTR la[100000]; SCRIPT_ANALYSIS sa = {0};
            int n = parse_list(tok[1], tmp), k;
            for (k = 0; k < n; k++) str[k] = tmp[k];
            BREAK_line(str, n, &sa, la);
            for (k = 0; k < n; k++) { BYTE b; memcpy(&b, &la[k], 1); printf("%s%x", k ? "," : "", b); }
            printf("\n");
        }
        else if (!strcmp(tok[0], "D"))
        {
            static WORD lv[100000], ov[100000], st[100000];
            SCRIPT_CONTROL c; SCRIPT_STATE s; unsigned cv = strtoul(tok[1], 0, 16), sv = strtoul(tok[2], 0, 16);
            int n = parse_list(tok[3], tmp), k;
            memcpy(&c, &cv, 4); memcpy(&s, &sv, 2);
            for (k = 0; k < n; k++) { str[k] = tmp[k]; lv[k] = 0; }
            BIDI_DetermineLevels(str, n, &s, &c, lv, ov);
            BIDI_GetStrengths(str, n, &c, st);
            for (k = 0; k < n; k++) printf("%s%x", k ? "," : "", lv[k]);
            printf(" ");
            for (k = 0; k < n; k++) printf("%s%x", k ? "," : "", ov[k]);
            printf(" ");
            for (k = 0; k < n; k++) printf("%s%x", k ? "," : "", st[k]);
            printf("\n");
        }
        fflush(stdout);
    }
    return 0;
}
