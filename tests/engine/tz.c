/* tz.exe <out file>: the time zone as a Windows app sees it, one field per line: kernel32's
 * GetDynamicTimeZoneInformation, GetTimeZoneInformation and GetTimeZoneInformationForYear, and
 * ntdll's RtlQueryDynamicTimeZoneInformation (the raw result, display names still registry
 * references). Engine patches 0023/0024 (the cross-process time zone cache)
 * must not change a byte of it: the probe compares a recording (Wine's own) pass with cached
 * ones, and checks that registry and host zone changes are seen. Built 64- and 32-bit. */
#include <windows.h>
#include <stdio.h>

typedef NTSTATUS (WINAPI *rtl_query_fn)(DYNAMIC_TIME_ZONE_INFORMATION *);

static FILE *out;

static void str(const char *what, const WCHAR *s)
{
    fprintf(out, "%s=", what);
    for (; *s; s++) fprintf(out, *s < 128 && *s >= 32 ? "%c" : "\\u%04x", *s);
    fprintf(out, "\n");
}

static void date(const char *what, const SYSTEMTIME *t)
{
    fprintf(out, "%s=%u-%u-%u dow %u %u:%u:%u.%u\n", what, t->wYear, t->wMonth, t->wDay, t->wDayOfWeek,
            t->wHour, t->wMinute, t->wSecond, t->wMilliseconds);
}

static void tzi(const char *what, const TIME_ZONE_INFORMATION *t)
{
    char k[64];
    snprintf(k, sizeof(k), "%s.Bias=%ld\n", what, t->Bias); fputs(k, out);
    snprintf(k, sizeof(k), "%s.StandardName", what); str(k, t->StandardName);
    snprintf(k, sizeof(k), "%s.StandardDate", what); date(k, &t->StandardDate);
    fprintf(out, "%s.StandardBias=%ld\n", what, t->StandardBias);
    snprintf(k, sizeof(k), "%s.DaylightName", what); str(k, t->DaylightName);
    snprintf(k, sizeof(k), "%s.DaylightDate", what); date(k, &t->DaylightDate);
    fprintf(out, "%s.DaylightBias=%ld\n", what, t->DaylightBias);
}

static void dtzi(const char *what, const DYNAMIC_TIME_ZONE_INFORMATION *d)
{
    char k[64];
    tzi(what, (const TIME_ZONE_INFORMATION *)d);
    snprintf(k, sizeof(k), "%s.TimeZoneKeyName", what); str(k, d->TimeZoneKeyName);
    fprintf(out, "%s.DynamicDaylightTimeDisabled=%u\n", what, d->DynamicDaylightTimeDisabled);
}

int main(int argc, char **argv)
{
    DYNAMIC_TIME_ZONE_INFORMATION d, raw;
    TIME_ZONE_INFORMATION t, y;
    SYSTEMTIME now;
    rtl_query_fn rtl = (rtl_query_fn)GetProcAddress(GetModuleHandleA("ntdll.dll"), "RtlQueryDynamicTimeZoneInformation");
    DWORD id;

    if (argc < 2 || !(out = fopen(argv[1], "w"))) return 2;
    memset(&d, 0x55, sizeof(d));
    id = GetDynamicTimeZoneInformation(&d);
    fprintf(out, "GetDynamicTimeZoneInformation=%lu\n", id);
    dtzi("dyn", &d);
    memset(&t, 0x55, sizeof(t));
    fprintf(out, "GetTimeZoneInformation=%lu\n", GetTimeZoneInformation(&t));
    tzi("tz", &t);
    GetSystemTime(&now);
    memset(&y, 0x55, sizeof(y));
    fprintf(out, "GetTimeZoneInformationForYear=%d\n", GetTimeZoneInformationForYear(now.wYear, NULL, &y));
    tzi("year", &y);
    memset(&raw, 0x55, sizeof(raw));
    fprintf(out, "RtlQueryDynamicTimeZoneInformation=%lx\n", rtl ? rtl(&raw) : 0xdead);
    dtzi("rtl", &raw);
    fclose(out);
    return id == TIME_ZONE_ID_INVALID;
}
