/*
 * Engine probe `httpfull` (patch 0085, http.sys receive buffer).
 * http.sys reads a connection into an 8 KiB buffer. A client sends a POST whose headers and body
 * are exactly 8,192 bytes with a GET pipelined right behind it, in one send(). The application
 * holds the first request for 500 ms (the buffer is full and the GET waits in the socket; upstream
 * Wine then asked recv() for 0 bytes, took its 0 for the peer's shutdown and dropped the
 * connection), answers it, then must receive the GET and answer it; the client must get both
 * answers.
 *
 *   httpfull.exe        (prints one line per check, "httpfull done" at the end; exit 0 = all passed)
 */
#include <winsock2.h>
#include <windows.h>
#include <http.h>
#include <stdio.h>
#include <string.h>

static int failures;
static unsigned short port;

/* llvm-mingw has no httpapi import library: the calls are looked up */
static ULONG (WINAPI *pHttpInitialize)(HTTPAPI_VERSION, ULONG, void *);
static ULONG (WINAPI *pHttpTerminate)(ULONG, void *);
static ULONG (WINAPI *pHttpCreateHttpHandle)(HANDLE *, ULONG);
static ULONG (WINAPI *pHttpAddUrl)(HANDLE, const WCHAR *, void *);
static ULONG (WINAPI *pHttpRemoveUrl)(HANDLE, const WCHAR *);
static ULONG (WINAPI *pHttpReceiveHttpRequest)(HANDLE, HTTP_REQUEST_ID, ULONG, HTTP_REQUEST *, ULONG, ULONG *, OVERLAPPED *);
static ULONG (WINAPI *pHttpSendHttpResponse)(HANDLE, HTTP_REQUEST_ID, ULONG, HTTP_RESPONSE *, void *, ULONG *, void *,
                                            ULONG, OVERLAPPED *, void *);
#define HttpInitialize pHttpInitialize
#define HttpTerminate pHttpTerminate
#define HttpCreateHttpHandle pHttpCreateHttpHandle
#define HttpAddUrl pHttpAddUrl
#define HttpRemoveUrl pHttpRemoveUrl
#define HttpReceiveHttpRequest pHttpReceiveHttpRequest
#define HttpSendHttpResponse pHttpSendHttpResponse

static void check(int ok, const char *what)
{
    printf("%s %s\n", ok ? "ok" : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static char client_got[4096];
static int client_len;

static DWORD WINAPI client(void *arg)
{
    static char req[8192 + 256];
    struct sockaddr_in sa = {0};
    char head[256];
    int body = 8000, hlen, total, n;
    DWORD t0;
    SOCKET s = socket(AF_INET, SOCK_STREAM, 0);

    /* headers + body == 8192 exactly (the Content-Length's digits change the header length) */
    for (;;)
    {
        hlen = sprintf(head, "POST /a HTTP/1.1\r\nHost: localhost:%u\r\nContent-Length: %d\r\n\r\n", port, body);
        if (hlen + body == 8192) break;
        body = 8192 - hlen;
    }
    memcpy(req, head, hlen);
    memset(req + hlen, 'x', body);
    total = 8192 + sprintf(req + 8192, "GET /b HTTP/1.1\r\nHost: localhost:%u\r\n\r\n", port);

    sa.sin_family = AF_INET;
    sa.sin_port = htons(port);
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (connect(s, (struct sockaddr *)&sa, sizeof(sa)) || send(s, req, total, 0) != total)
    {
        printf("client: connect/send failed %d\n", WSAGetLastError());
        return 1;
    }
    t0 = GetTickCount();
    while (GetTickCount() - t0 < 15000 && client_len < (int)sizeof(client_got) - 1)
    {
        n = recv(s, client_got + client_len, sizeof(client_got) - 1 - client_len, 0);
        if (n <= 0) break;
        client_len += n;
        client_got[client_len] = 0;
        if (strstr(client_got, "\r\n\r\none") && strstr(client_got, "\r\n\r\ntwo")) break;
    }
    closesocket(s);
    return 0;
}

static ULONG respond(HANDLE queue, HTTP_REQUEST_ID id, const char *text)
{
    HTTP_RESPONSE_V1 resp = {0};
    HTTP_DATA_CHUNK chunk = {0};
    ULONG sent = 0;

    resp.StatusCode = 200;
    resp.pReason = "OK";
    resp.ReasonLength = 2;
    resp.Headers.KnownHeaders[HttpHeaderContentLength].pRawValue = "3";
    resp.Headers.KnownHeaders[HttpHeaderContentLength].RawValueLength = 1;
    chunk.DataChunkType = HttpDataChunkFromMemory;
    chunk.FromMemory.pBuffer = (void *)text;
    chunk.FromMemory.BufferLength = 3;
    resp.EntityChunkCount = 1;
    resp.pEntityChunks = &chunk;
    return HttpSendHttpResponse(queue, id, 0, (HTTP_RESPONSE *)&resp, NULL, &sent, NULL, 0, NULL, NULL);
}

int main(void)
{
    static char buf[16384];
    HTTP_REQUEST_V1 *req = (HTTP_REQUEST_V1 *)buf;
    HTTPAPI_VERSION v1 = HTTPAPI_VERSION_1;
    WCHAR url[64];
    HANDLE queue = NULL, t, ev;
    OVERLAPPED ov = {0};
    WSADATA wsa;
    ULONG ret, got = 0;

    HMODULE api = LoadLibraryA("httpapi.dll");

    check(api != NULL, "httpapi.dll");
    if (!api) return 1;
#define LOOKUP(f) p##f = (void *)GetProcAddress(api, #f)
    LOOKUP(HttpInitialize); LOOKUP(HttpTerminate); LOOKUP(HttpCreateHttpHandle); LOOKUP(HttpAddUrl);
    LOOKUP(HttpRemoveUrl); LOOKUP(HttpReceiveHttpRequest); LOOKUP(HttpSendHttpResponse);
    WSAStartup(MAKEWORD(2, 2), &wsa);
    port = 50000 + (unsigned short)(GetCurrentProcessId() % 5000);
    swprintf(url, 64, L"http://localhost:%u/", port);
    ret = HttpInitialize(v1, HTTP_INITIALIZE_SERVER, NULL);
    check(!ret, "HttpInitialize");
    ret = HttpCreateHttpHandle(&queue, 0);
    check(!ret, "HttpCreateHttpHandle");
    ret = HttpAddUrl(queue, url, NULL);
    check(!ret, "HttpAddUrl");
    if (failures) return 1;

    t = CreateThread(NULL, 0, client, NULL, 0, NULL);

    ret = HttpReceiveHttpRequest(queue, HTTP_NULL_ID, 0, (HTTP_REQUEST *)req, sizeof(buf), &got, NULL);
    check(!ret && req->RawUrlLength >= 2 && !memcmp(req->pRawUrl, "/a", 2), "the 8,192-byte POST arrives");
    Sleep(500); /* hold it: the buffer is full, the GET waits in the socket */
    check(!ret && !respond(queue, req->RequestId, "one"), "answer the POST");

    ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    ov.hEvent = ev;
    memset(buf, 0, sizeof(buf));
    ret = HttpReceiveHttpRequest(queue, HTTP_NULL_ID, 0, (HTTP_REQUEST *)req, sizeof(buf), NULL, &ov);
    if (ret == ERROR_IO_PENDING)
        ret = WaitForSingleObject(ev, 10000) ? WAIT_TIMEOUT : (GetOverlappedResult(queue, &ov, &got, FALSE) ? 0 : GetLastError());
    check(!ret && req->RawUrlLength >= 2 && !memcmp(req->pRawUrl, "/b", 2), "the pipelined GET arrives");
    if (!ret) check(!respond(queue, req->RequestId, "two"), "answer the GET");
    else CancelIoEx(queue, &ov);

    WaitForSingleObject(t, 20000);
    check(strstr(client_got, "\r\n\r\none") != NULL, "the client gets the first answer");
    check(strstr(client_got, "\r\n\r\ntwo") != NULL, "the client gets the second answer");

    HttpRemoveUrl(queue, url);
    CloseHandle(queue);
    HttpTerminate(HTTP_INITIALIZE_SERVER, NULL);
    printf("httpfull done, %d failures\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
