import sys
p = sys.argv[1]
lines = [
 b'',
 b'[Software\\\\LicProbe3\\\\Base] 1794400540',
 b'\x0b[Software\\\\LicProbe3\\\\VT] 1794400540',
 b'"in_vt"="v1"',
 b'\x0c[Software\\\\LicProbe3\\\\FF] 1794400540',
 b'"in_ff"="v2"',
 b'\xe2\x80\x83[Software\\\\LicProbe3\\\\EM] 1794400540',
 b'"after_em"="v3"',
 b'\x0b"vt_val"="v4"',
 b'"sp1"\x0b=\x0c"v5"',
 b'\r"cr_lead"="v6"',
 b'',
]
with open(p,'ab') as f:
    f.write(b'\n'.join(lines)+b'\n')
