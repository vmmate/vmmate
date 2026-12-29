#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Generate crates/vmmate-crt/src/math/data.rs from Wine's libs/musl/src/math/*_data.c.

Usage: scripts/gen-crt-mathdata.py WINE_SRC > crates/vmmate-crt/src/math/data.rs
       rustfmt --edition 2024 crates/vmmate-crt/src/math/data.rs

WINE_SRC is a Wine 11.0 checkout (libs/musl). Each initializer element is evaluated in IEEE
double (hex float literals exactly, then the C expression's * and / by powers of two), so every
value is the one the C compiler stores; doubles are written as bit patterns.
"""
import ast
import re
import struct
import sys

FILES = [
    ('exp_data.c', {'N': 128.0}, [
        ('invln2N', 'EXP_INVLN2N', 'one'), ('negln2hiN', 'EXP_NEGLN2HIN', 'one'),
        ('negln2loN', 'EXP_NEGLN2LON', 'one'), ('poly', 'EXP_POLY', 'arr'),
        ('exp2_shift', 'EXP2_SHIFT', 'one'), ('exp2_poly', 'EXP2_POLY', 'arr'),
        ('tab', 'EXP_TAB', 'u64')]),
    ('log_data.c', {'N': 128.0}, [
        ('ln2hi', 'LOG_LN2HI', 'one'), ('ln2lo', 'LOG_LN2LO', 'one'), ('poly', 'LOG_POLY', 'arr'),
        ('poly1', 'LOG_POLY1', 'arr'), ('tab', 'LOG_TAB', 'arr'), ('tab2', 'LOG_TAB2', 'arr')]),
    ('log2_data.c', {'N': 64.0}, [
        ('invln2hi', 'LOG2_INVLN2HI', 'one'), ('invln2lo', 'LOG2_INVLN2LO', 'one'),
        ('poly', 'LOG2_POLY', 'arr'), ('poly1', 'LOG2_POLY1', 'arr'), ('tab', 'LOG2_TAB', 'arr'),
        ('tab2', 'LOG2_TAB2', 'arr')]),
    ('pow_data.c', {'N': 128.0}, [
        ('ln2hi', 'POW_LN2HI', 'one'), ('ln2lo', 'POW_LN2LO', 'one'), ('poly', 'POW_POLY', 'arr'),
        ('tab', 'POW_TAB', 'arr')]),
    ('exp2f_data.c', {'N': 32.0}, [
        ('tab', 'EXP2F_TAB', 'u64'), ('shift_scaled', 'EXP2F_SHIFT_SCALED', 'one'),
        ('poly', 'EXP2F_POLY', 'arr'), ('invln2_scaled', 'EXP2F_INVLN2_SCALED', 'one'),
        ('poly_scaled', 'EXP2F_POLY_SCALED', 'arr')]),
    ('logf_data.c', {}, [('tab', 'LOGF_TAB', 'arr'), ('ln2', 'LOGF_LN2', 'one'), ('poly', 'LOGF_POLY', 'arr')]),
    ('log2f_data.c', {}, [('tab', 'LOG2F_TAB', 'arr'), ('poly', 'LOG2F_POLY', 'arr')]),
    ('powf_data.c', {'POWF_SCALE': 32.0}, [('tab', 'POWF_TAB', 'arr'), ('poly', 'POWF_POLY', 'arr')]),
]

DEFINES = {'EXP_USE_TOINT_NARROW': False, '__FP_FAST_FMA': False}
HEXF = re.compile(r'[-+]?0x[0-9a-fA-F]*\.?[0-9a-fA-F]*p[-+]?\d+f?|0x[0-9a-fA-F]+\.0p[-+]?\d+')


def preprocess(text):
    text = re.sub(r'/\*.*?\*/', '', text, flags=re.S)
    text = re.sub(r'//[^\n]*', '', text)
    out, keep = [], [True]
    macro = None
    for line in text.split('\n'):
        s = line.strip()
        if s.startswith('#if'):
            neg = s.startswith('#if !')
            name = s.split()[-1].lstrip('!')
            keep.append(keep[-1] and (DEFINES[name] != neg))
            continue
        if s.startswith('#else'):
            keep[-1] = not keep[-1] and keep[-2]
            continue
        if s.startswith('#endif'):
            keep.pop()
            continue
        if s.startswith('#define A('):
            macro = s[len('#define '):]
            continue
        if s.startswith('#') or not keep[-1]:
            continue
        out.append(line)
    body = '\n'.join(out)
    if macro:
        m = re.match(r'A\((\w+), (\w+), (\w+)\) (.*)', macro)
        params, template = m.groups()[:3], m.group(4)

        def expand(mm):
            args = [a.strip() for a in mm.group(1).split(',')]
            t = template
            for p, a in zip(params, args):
                t = re.sub(r'\b%s\b' % p, a, t)
            return t
        body = re.sub(r'\bA\(([^)]*)\)', expand, body)
    return body


def evaluate(expr, consts):
    expr = expr.strip()
    expr = HEXF.sub(lambda m: repr(float.fromhex(m.group(0).rstrip('f'))), expr)
    for k, v in consts.items():
        expr = re.sub(r'\b%s\b' % k, repr(v), expr)
    if re.fullmatch(r'0x[0-9a-fA-F]+', expr):
        return int(expr, 16)
    node = ast.parse(expr, mode='eval').body

    def ev(n):
        if isinstance(n, ast.Constant):
            return float(n.value)
        if isinstance(n, ast.UnaryOp) and isinstance(n.op, ast.USub):
            return -ev(n.operand)
        if isinstance(n, ast.BinOp) and type(n.op) in (ast.Mult, ast.Div):
            a, b = ev(n.left), ev(n.right)
            return a * b if isinstance(n.op, ast.Mult) else a / b
        raise ValueError(expr)
    return ev(node)


def fields(body):
    start = body.index('{', body.index('=')) + 1
    s = body[start:body.rindex('}')]
    res = {}
    for m in re.finditer(r'\.(\w+)\s*=\s*', s):
        i = m.end()
        if s[i] == '{':
            depth, j = 0, i
            while True:
                if s[j] == '{':
                    depth += 1
                elif s[j] == '}':
                    depth -= 1
                    if depth == 0:
                        break
                j += 1
            items = s[i:j + 1].replace('{', ' ').replace('}', ' ')
            res[m.group(1)] = [t for t in (x.strip() for x in items.split(',')) if t]
        else:
            j = s.index(',', i) if ',' in s[i:] else len(s)
            res[m.group(1)] = s[i:j].strip()
    return res


def bits(v):
    return struct.unpack('<Q', struct.pack('<d', v))[0]


def main():
    src = sys.argv[1] + '/libs/musl/src/math/'
    print('// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)')
    print('//! Tables of Wine\'s musl libm (libs/musl/src/math/*_data.c, ARM optimized-routines, MIT: Copyright ©')
    print('//! 2017-2018 Arm Limited; the licence text is in ../math.rs and licenses/musl-1.2.3/COPYRIGHT), as bit patterns:')
    print('//! generated by scripts/gen-crt-mathdata.py from Wine 11.0, so no literal is re-rounded.')
    print()
    print('#![allow(clippy::unreadable_literal, reason = "generated bit patterns")]')
    print()
    print('const fn d(bits: u64) -> f64 {\n    f64::from_bits(bits)\n}')
    print()
    for fname, consts, wanted in FILES:
        f = fields(preprocess(open(src + fname).read()))
        for field, name, kind in wanted:
            v = f[field]
            if kind == 'one':
                print('pub const %s: f64 = d(0x%016x);' % (name, bits(evaluate(v, consts))))
                continue
            vals = [evaluate(x, consts) for x in v]
            if kind == 'u64':
                print('pub static %s: [u64; %d] = [' % (name, len(vals)), end='')
                for i, x in enumerate(vals):
                    print('%s0x%016x,' % ('\n    ' if i % 4 == 0 else ' ', x), end='')
            else:
                print('pub static %s: [f64; %d] = [' % (name, len(vals)), end='')
                for i, x in enumerate(vals):
                    print('%sd(0x%016x),' % ('\n    ' if i % 3 == 0 else ' ', bits(x)), end='')
            print('\n];')


main()
