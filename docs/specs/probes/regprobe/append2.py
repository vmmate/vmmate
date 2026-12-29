import sys
p = sys.argv[1]
lines = [
 b'',
 b'[Software\\\\LicProbe2\\x5cSep] 1794400540',
 b'"in_sep"="s1"',
 b'',
 b'[Software\\\\LicProbe2\\\\Names] 1794400540',
 b'"\\18"="s2"',
 b'"a\\0b"="s3"',
 b'"\\u0041"="s4"',
 b'  @="s5"',
 b'"\\x5c"="s6"',
 b'"\\377"="s7"',
 b'"\\xZZ"="s8"',
 b'"trailing\\\\"="s9"',
 b'"WINEDEBUG" ="s10"',
 b'',
 b'[Software\\\\LicProbe2\\\\Dup] 1794400540',
 b'"Same"="first"',
 b'"same"="second"',
 b'',
 b'[software\\\\licprobe2\\\\dup] 1794400540',
 b'"Other"="third"',
 b'',
]
with open(p,'ab') as f:
    f.write(b'\n'.join(lines)+b'\n')
