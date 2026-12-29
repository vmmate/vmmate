import sys
p = sys.argv[1]
lines = [
 b'',
 b'[Software\\\\LicProbe4\\\\Base] 1794400540',
 b'"c1"="v1"\\',
 b'"c1next"="n1"',
 b'"c2"="v2"\\',
 b'[Software\\\\LicProbe4\\\\Hidden] 1794400540',
 b'"c2key"="n2"',
 b'[Software\\\\LicProbe4\\\\Base3] 1794400540',
 b'"c3"="v3" \\',
 b'"c3next"="n3"',
 b'"c4"=str(2):"v4"\\',
 b'"c4next"="n4"',
 b'"c5"="a\\\\"\\',
 b'"c5next"="n5"',
 b'"c6"=dword:00000006\\',
 b'"c6next"="n6"',
 b'"c7"="v7"',
 b'',
]
with open(p,'ab') as f:
    f.write(b'\n'.join(lines)+b'\n')
