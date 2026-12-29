#!/usr/bin/env python3 -I
"""Write compat-v1's sample input files (tests/compat/files/v1/): small, deterministic documents the
suite's "real action" opens in each app (a text file in an editor, an image in a viewer, a clip in a
player, a PDF in a reader). Pure Python except the MP3/MP4 clips, which come from Homebrew's ffmpeg
(test patterns only, no third-party media). Rerun after changing a generator; the files are committed.

Every text sample carries the marker COMPATV1 so a check can look for it (window title, get_text,
read_text, a saved copy)."""
import io
import os
import shutil
import struct
import subprocess
import wave
import zipfile
import zlib

OUT = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "tests/compat/files/v1")
MARK = "COMPATV1"


def write_png(path, w, h):
    rows = []
    for y in range(h):
        row = bytearray(b"\0")
        for x in range(w):
            row += bytes(((x * 255) // w, (y * 255) // h, 128 if (x // 8 + y // 8) % 2 else 32))
        rows.append(bytes(row))
    data = zlib.compress(b"".join(rows), 9)

    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
                + chunk(b"IDAT", data) + chunk(b"IEND", b""))


def write_bmp(path, w, h):
    row = (w * 3 + 3) & ~3
    img = bytearray()
    for y in range(h):
        line = bytearray()
        for x in range(w):
            line += bytes((200 if (x // 8 + y // 8) % 2 else 40, (y * 255) // h, (x * 255) // w))
        img += line + b"\0" * (row - len(line))
    hdr = b"BM" + struct.pack("<IHHI", 54 + len(img), 0, 0, 54) + struct.pack("<IiiHHIIiiII", 40, w, h, 1, 24, 0, len(img), 2835, 2835, 0, 0)
    open(path, "wb").write(hdr + img)


def write_wav(path, secs=2, rate=8000):
    import math
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(b"".join(struct.pack("<h", int(8000 * math.sin(2 * math.pi * 440 * i / rate))) for i in range(rate * secs)))


def write_pdf(path):
    text = f"BT /F1 24 Tf 72 720 Td ({MARK} sample PDF) Tj ET"
    objs = ["<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
            f"<< /Length {len(text)} >>\nstream\n{text}\nendstream",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"]
    out = io.BytesIO()
    out.write(b"%PDF-1.4\n")
    offs = []
    for i, o in enumerate(objs, 1):
        offs.append(out.tell())
        out.write(f"{i} 0 obj\n{o}\nendobj\n".encode())
    x = out.tell()
    out.write(f"xref\n0 {len(objs) + 1}\n0000000000 65535 f \n".encode())
    for o in offs:
        out.write(f"{o:010d} 00000 n \n".encode())
    out.write(f"trailer\n<< /Size {len(objs) + 1} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n".encode())
    open(path, "wb").write(out.getvalue())


def main():
    os.makedirs(OUT, exist_ok=True)
    p = lambda n: os.path.join(OUT, n)  # noqa: E731
    open(p("sample.txt"), "w", newline="\r\n").write(f"{MARK} sample text\nThe quick brown fox jumps over the lazy dog.\n0123456789\n")
    open(p("sample.csv"), "w", newline="\r\n").write(f"name,amount,date\n{MARK},12.50,2026-10-27\nrent,800.00,2026-10-01\n")
    open(p("sample.html"), "w").write(f"<!doctype html><html><head><title>{MARK} page</title></head><body><h1>{MARK}</h1><p>Local test page.</p></body></html>\n")
    open(p("sample.rtf"), "w").write("{\\rtf1\\ansi{\\fonttbl\\f0\\fswiss Helvetica;}\\f0\\pard " + MARK + " sample rich text\\par}\n")
    open(p("sample.svg"), "w").write(f'<svg xmlns="http://www.w3.org/2000/svg" width="200" height="120"><rect width="200" height="120" fill="#3a6"/><circle cx="100" cy="60" r="40" fill="#fc3"/><text x="10" y="110">{MARK}</text></svg>\n')
    open(p("sample.py"), "w").write(f"import sys, json\nprint('{MARK}', sys.version_info[:2], json.dumps({{'ok': 1 + 1}}))\n")
    open(p("sample.js"), "w").write(f"const os = require('os');\nconsole.log('{MARK}', process.version, os.platform(), [1,2,3].map(x => x * 2).join(','));\n")
    write_png(p("sample.png"), 160, 100)
    write_bmp(p("sample.bmp"), 160, 100)
    write_wav(p("sample.wav"))
    write_pdf(p("sample.pdf"))
    with zipfile.ZipFile(p("sample.zip"), "w", zipfile.ZIP_DEFLATED) as z:
        info = zipfile.ZipInfo("sample.txt", date_time=(2026, 10, 27, 0, 0, 0))
        z.writestr(info, f"{MARK} inside a zip\n")
    ff = shutil.which("ffmpeg") or "/opt/homebrew/bin/ffmpeg"
    q = ["-hide_banner", "-loglevel", "error", "-y"]
    subprocess.run([ff, *q, "-f", "lavfi", "-i", "sine=frequency=440:duration=3", "-ac", "1", "-b:a", "32k",
                    "-map_metadata", "-1", "-fflags", "+bitexact", "-flags", "+bitexact", p("sample.mp3")], check=True)
    subprocess.run([ff, *q, "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=4", "-f", "lavfi", "-i",
                    "sine=frequency=330:duration=4", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "veryslow",
                    "-crf", "35", "-c:a", "aac", "-b:a", "32k", "-shortest", "-map_metadata", "-1", "-fflags", "+bitexact", "-flags", "+bitexact", p("sample.mp4")], check=True)
    for n in sorted(os.listdir(OUT)):
        print(n, os.path.getsize(p(n)))


if __name__ == "__main__":
    main()
