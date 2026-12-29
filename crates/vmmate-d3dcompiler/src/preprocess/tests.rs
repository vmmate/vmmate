//! D3DPreprocess: asm.c `d3dpreprocess_test` and hlsl_d3d9.c `test_include` expectations,
//! plus the C99 6.10.3.5 examples.

use super::*;

fn run(src: &str, defs: &[(&str, &str)], inc: &mut dyn Includer) -> Output {
    let d: Vec<_> = defs
        .iter()
        .map(|(n, v)| (n.as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect();
    preprocess(src.as_bytes(), b"main.fx", &d, inc)
}

/// The output's text lines (no `#line` markers, no blank lines).
fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.text)
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("#line"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn ok(src: &str) -> String {
    let o = run(src, &[], &mut NoIncludes);
    assert!(!o.failed, "{}", String::from_utf8_lossy(&o.messages));
    text(&o)
}

#[test]
fn defines_and_quotes() {
    let o = run(
        "vs.1.1\nmov DEF2, v0\n",
        &[("DEF1", "10 + 15"), ("DEF2", "r0")],
        &mut NoIncludes,
    );
    assert!(!o.failed);
    assert_eq!(text(&o), "vs.1.1\nmov r0, v0");
    // asm.c quotation_marks_test: unmatched quotes inside assembly comments are fine
    assert_eq!(
        ok("vs.1.1\n; ' comment\n; \" comment\nmov 0, v0\n"),
        "vs.1.1\n; ' comment\n; \" comment\nmov 0, v0"
    );
}

#[test]
fn macros() {
    assert_eq!(ok("#define f(a) a+1\nf(f(2))\n"), "2+1+1");
    assert_eq!(ok("#define x x+1\nx\n"), "x+1");
    assert_eq!(ok("#define f(a) a\n#define g f\ng(3) f\n"), "3 f");
    assert_eq!(
        ok("#define cat(a,b) a##b\ncat(,x) cat(1,2) cat(a,)\n"),
        "x 12 a"
    );
    assert_eq!(ok("#define E\n#define F() 7\n[E] F()\n"), "[] 7");
    assert_eq!(ok("#define m -\n-m\n"), "- -");
    assert_eq!(
        ok("/* c */ float4 a; // d\nfloat /* e\n f */ b;\n"),
        "float4 a;\nfloat b;"
    );
}

#[test]
fn c99_examples() {
    let src = "#define hash_hash # ## #\n#define mkstr(a) # a\n#define in_between(a) mkstr(a)\n\
               #define join(c, d) in_between(c hash_hash d)\nchar p[] = join(x, y);\n";
    assert_eq!(ok(src), "char p[] = \"x ## y\";");
    let src = "#define showlist(...) puts(#__VA_ARGS__)\n#define report(test, ...) ((test)?puts(#test):\\\n printf(__VA_ARGS__))\n\
               showlist(The first, second, and third items.);\nreport(x>y, \"x is %d but y is %d\", x, y);\n";
    assert_eq!(
        ok(src),
        "puts(\"The first, second, and third items.\");\n((x>y)?puts(\"x>y\"): printf(\"x is %d but y is %d\", x, y));"
    );
    let src = "#define x 3\n#define f(a) f(x * (a))\n#undef x\n#define x 2\n#define g f\n#define z z[0]\n\
               #define h g(~\n#define m(a) a(w)\n#define w 0,1\n#define t(a) a\n\
               f(y+1) + f(f(z)) % t(t(g)(0) + t)(1);\ng(x+(3,4)-w) | h 5) & m\n(f)^m(m);\n";
    assert_eq!(
        ok(src).replace(' ', ""),
        "f(2*(y+1))+f(2*(f(2*(z[0]))))%f(2*(0))+t(1);\nf(2*(2+(3,4)-0,1))|f(2*(~5))&f(2*(0,1))^m(0,1);"
    );
}

#[test]
fn conditionals() {
    let src = "#define A 2\n#if defined(A) && A > 1 ? 1 : 1/0\nyes\n#elif 1\nno\n#else\nno\n#endif\n\
               #ifdef B\n#bogus directive\n#if 1/0\n#endif\n#else\nelse\n#endif\n#ifndef B\nnb\n#endif\n\
               #if 0x10 == 020 && 'a' == 97 && -1 < 0 && (1 << 4) == 16 && !defined B\nnum\n#endif\n";
    assert_eq!(ok(src), "yes\nelse\nnb\nnum");
    let o = run("a\n#if 1\n#error stop here\n#endif\n", &[], &mut NoIncludes);
    assert!(o.failed);
    assert_eq!(
        String::from_utf8_lossy(&o.messages),
        "main.fx(3): error: #error stop here\n"
    );
    for bad in [
        "#if\n#endif\n",
        "#if 1/0\n#endif\n",
        "#if 1\n",
        "#endif\n",
        "#foo\n",
        "#if (1\n#endif\n",
    ] {
        assert!(run(bad, &[], &mut NoIncludes).failed, "{bad}");
    }
}

#[test]
fn lines() {
    let o = run(
        "f(1,\n2)\nx\n#define f(a,b) a b\nf(1,\n2) __LINE__\n__LINE__\n#line 100 \"other.fx\"\n__LINE__ __FILE__\n",
        &[],
        &mut NoIncludes,
    );
    assert!(!o.failed);
    let s = String::from_utf8_lossy(&o.text).into_owned();
    assert_eq!(
        s,
        "#line 1 \"main.fx\"\nf(1,\n2)\nx\n\n1 2 6\n#line 7 \"main.fx\"\n7\n#line 100 \"other.fx\"\n100 \"other.fx\"\n"
    );
}

struct Mock {
    files: Vec<(&'static str, &'static str)>,
    opened: Vec<(bool, String, usize)>,
    closed: Vec<usize>,
}

impl Includer for Mock {
    fn open(&mut self, system: bool, name: &[u8], parent: usize) -> Option<(Vec<u8>, usize)> {
        let name = String::from_utf8_lossy(name).into_owned();
        self.opened.push((system, name.clone(), parent));
        let k = self.files.iter().position(|(n, _)| *n == name)?;
        Some((self.files[k].1.as_bytes().to_vec(), k + 100))
    }
    fn close(&mut self, token: usize) {
        self.closed.push(token);
    }
}

#[test]
fn includes() {
    // asm.c testD3DInclude_open: parent data, include types, files without a NUL
    let mut m = Mock {
        files: vec![
            ("incl.vsh", "#define REGISTER r0\nvs.1.1\n"),
            ("incl2.vsh", "#include \"incl3.vsh\"\n"),
            ("incl3.vsh", "vs.1.1\n"),
            ("incl4.vsh", "#include <incl3.vsh>\n"),
            ("once.h", "#pragma once\nonce\n"),
        ],
        opened: vec![],
        closed: vec![],
    };
    let o = run("#include \"incl.vsh\"\nmov REGISTER, v0\n", &[], &mut m);
    assert_eq!(text(&o), "vs.1.1\nmov r0, v0");
    let o = run("#include <incl4.vsh>\nmov REGISTER, v0\n", &[], &mut m);
    assert!(!o.failed);
    assert_eq!(text(&o), "vs.1.1\nmov REGISTER, v0");
    assert_eq!(
        m.opened,
        [
            (false, "incl.vsh".into(), 0),
            (true, "incl4.vsh".into(), 0),
            (true, "incl3.vsh".into(), 103)
        ]
    );
    assert_eq!(m.closed, [100, 102, 103]);
    let o = run(
        "#include \"once.h\"\n#include \"once.h\"\n#include \"missing.h\"\n",
        &[],
        &mut m,
    );
    assert!(o.failed);
    assert_eq!(text(&o), "once");
    assert_eq!(
        String::from_utf8_lossy(&o.messages),
        "main.fx(3): error: failed to open source file: 'missing.h'\n"
    );
    let s =
        String::from_utf8_lossy(&run("#include \"incl3.vsh\"\nb\n", &[], &mut m).text).into_owned();
    assert_eq!(s, "#line 1 \"incl3.vsh\"\nvs.1.1\n#line 2 \"main.fx\"\nb\n");
    assert!(run("#include \"x.h\"\n", &[], &mut NoIncludes).failed);
}

#[test]
fn standard_file_include() {
    // hlsl_d3d9.c test_include: every include resolves from the main file's directory
    let dir = std::env::temp_dir().join(format!("vmmate-d3dc-pp-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("include")).unwrap();
    std::fs::write(dir.join("include/include1.h"), "#define LIGHT nope\n").unwrap();
    std::fs::write(dir.join("include1.h"), "#define LIGHT 1\n").unwrap();
    std::fs::write(
        dir.join("include/include2.h"),
        "#include \"include1.h\"\nfloat4 light_color = LIGHT;\n",
    )
    .unwrap();
    let src = "#include \"include/include2.h\"\n#if LIGHT != 1\n#error\n#endif";
    let o = preprocess(
        src.as_bytes(),
        b"x.ps",
        &[],
        &mut FileIncludes { base: dir.clone() },
    );
    assert!(!o.failed, "{}", String::from_utf8_lossy(&o.messages));
    assert_eq!(text(&o), "float4 light_color = 1;");
    let o = preprocess(
        src.as_bytes(),
        b"",
        &[],
        &mut FileIncludes {
            base: dir.join("nowhere"),
        },
    );
    assert!(o.failed);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn hostile() {
    // deep recursion through includes and long macro chains end with an error, not a crash
    let mut m = Mock {
        files: vec![("self.h", "#include \"self.h\"\n")],
        opened: vec![],
        closed: vec![],
    };
    assert!(run("#include \"self.h\"\n", &[], &mut m).failed);
    let mut src = String::from("#define m0 0\n");
    for k in 1..300 {
        src += &format!("#define m{k} m{} + 1\n", k - 1);
    }
    src += "#if m299 == 299\nok\n#endif\n";
    assert_eq!(ok(&src), "ok");
    for junk in [
        "#define\n",
        "#define f(\n",
        "#define f(a,\n",
        "#define f(a) #\nf(1)\n",
        "f(\n#define f(a)\nf(",
        "\"",
        "/*",
        "#if 'x\n#endif\n",
        "#line\n",
        "#include <a\n",
    ] {
        let _ = run(junk, &[], &mut NoIncludes);
    }
}

#[test]
#[ignore = "timing, run with --release --ignored"]
fn bench_preprocess() {
    let mut src = String::from(
        "#define CAT(a,b) a##b\n#define SQ(x) ((x)*(x))\n#define LIGHTS 4\n#define STR(x) #x\n",
    );
    for f in 0..2000 {
        src += &format!(
            "#if LIGHTS > {} || defined(FOO)\nfloat4 CAT(light,{f}) = SQ({f}.0) + SQ(LIGHTS); // comment\n#else\n/* nope */ int x{f};\n#endif\n",
            f % 8
        );
    }
    let t = std::time::Instant::now();
    let n = 20;
    let mut len = 0;
    for _ in 0..n {
        len += run(&src, &[], &mut NoIncludes).text.len();
    }
    eprintln!(
        "preprocess: {} bytes, {:.3} ms per call ({len})",
        src.len(),
        t.elapsed().as_secs_f64() * 1e3 / f64::from(n)
    );
}

#[test]
fn budgets() {
    // fuzz find: exponential includes exhausted memory; exponential macros likewise
    let mut m = Mock {
        files: vec![("x", "#include \"x\"\n#include \"x\"\nline\n")],
        opened: vec![],
        closed: vec![],
    };
    let o = run("#include \"x\"\n", &[], &mut m);
    assert!(o.failed);
    assert!(m.opened.len() <= MAX_INCLUDES as usize + 1);
    let mut src = String::from("#define a0 x x\n");
    for k in 1..40 {
        src += &format!("#define a{k} a{} a{}\n", k - 1, k - 1);
    }
    src += "a39\na39\n";
    let o = run(&src, &[], &mut NoIncludes);
    assert!(o.failed);
    assert!(String::from_utf8_lossy(&o.messages).contains("macro expansion too large"));
}

#[test]
fn deep_nesting() {
    // recursion bounds: deep parentheses in #if and deeply nested macro arguments
    let deep = format!(
        "#if {}1{}\n#endif\n",
        "(".repeat(100_000),
        ")".repeat(100_000)
    );
    assert!(run(&deep, &[], &mut NoIncludes).failed);
    let deep = format!("#if {}1\n#endif\n", "-".repeat(100_000));
    assert!(run(&deep, &[], &mut NoIncludes).failed);
    let deep = format!(
        "#define f(a) a\n{}1{}\n",
        "f(".repeat(100_000),
        ")".repeat(100_000)
    );
    assert!(run(&deep, &[], &mut NoIncludes).failed);
    let ok_nest = format!("#define f(a) a\n{}1{}\n", "f(".repeat(100), ")".repeat(100));
    assert_eq!(ok(&ok_nest), "1");
    // a long argument nested a little stays within the held-argument budget
    let long = format!(
        "#define f(a) a\n{}{}{}\n",
        "f(".repeat(8),
        "x ".repeat(20_000),
        ")".repeat(8)
    );
    assert_eq!(ok(&long).split_whitespace().count(), 20_000);
}

/// A token with a long hide set (an object-like chain) passed through a
/// long chain of function-like macros must stay cheap (it was cubic: n=3200 took 14.8 s).
fn hide_chain(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        s += &format!("#define O{i} O{}\n", i + 1);
    }
    s += &format!("#define O{n} x\n");
    for i in 0..n {
        s += &format!("#define G{i}(x) G{}(x)\n", i + 1);
    }
    s += &format!("#define G{n}(x) x\nG0(O0)\n");
    s
}

#[test]
fn hide_sets_linear() {
    let src = hide_chain(3200);
    assert!(src.len() > 100_000);
    let t = std::time::Instant::now();
    let o = run(&src, &[], &mut NoIncludes);
    let el = t.elapsed();
    eprintln!(
        "hide chain 3200: {} bytes, {:?}, failed {}",
        src.len(),
        el,
        o.failed
    );
    assert!(el.as_secs_f64() < if cfg!(debug_assertions) { 10.0 } else { 1.0 });
    assert_eq!(ok(&hide_chain(50)), "x");
}

/// #line numbers outside 1..=2147483647 are an error, not an overflow.
#[test]
fn line_out_of_range() {
    for n in [
        "0",
        "2147483648",
        "9223372036854775807",
        "99999999999999999999",
    ] {
        let o = run(
            &format!(
                "#line {n}
__LINE__
"
            ),
            &[],
            &mut NoIncludes,
        );
        assert!(o.failed, "{n}");
    }
    assert_eq!(
        ok("#line 2147483647
__LINE__
"),
        "2147483647"
    );
}

/// Heap bytes in use and the peak, per thread (tests run in parallel threads), for the
/// release-mode memory bounds below.
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static NOW: Cell<usize> = const { Cell::new(0) };
        static PEAK: Cell<usize> = const { Cell::new(0) };
    }

    pub struct Counting;

    // SAFETY: forwards to the system allocator; only counts.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let _ = NOW.try_with(|n| {
                n.set(n.get() + l.size());
                let _ = PEAK.try_with(|p| p.set(p.get().max(n.get())));
            });
            // SAFETY: the caller's layout.
            unsafe { System.alloc(l) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, l: Layout) {
            let _ = NOW.try_with(|n| n.set(n.get().saturating_sub(l.size())));
            // SAFETY: allocated above with this layout.
            unsafe { System.dealloc(ptr, l) }
        }
    }

    #[global_allocator]
    static A: Counting = Counting;

    /// Runs `f`; returns its result and the thread's peak heap growth in bytes.
    pub fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let base = NOW.with(Cell::get);
        PEAK.with(|p| p.set(base));
        let r = f();
        (r, PEAK.with(Cell::get) - base)
    }
}

fn bounded(name: &str, src: &str, secs: f64, mb: usize) -> Output {
    let t = std::time::Instant::now();
    let (o, peak) = heap::peak(|| run(src, &[], &mut NoIncludes));
    let el = t.elapsed().as_secs_f64();
    eprintln!(
        "{name}: {} KB source, {el:.3} s, peak heap {} MB, failed {}",
        src.len() / 1024,
        peak >> 20,
        o.failed
    );
    assert!(el < secs, "{name}: {el} s");
    assert!(peak < mb << 20, "{name}: peak {} MB", peak >> 20);
    o
}

/// A 300k-token object-like expansion carried through 1000 chained
/// function-like macros (618 KB): unions are shared per set and the budget is checked before
/// each, so memory stays bounded (it peaked at 1.2 GB).
#[test]
#[cfg_attr(debug_assertions, ignore = "release-mode bound: cargo test --release")]
fn wide_hide_chain_bounded() {
    let n = 1000;
    let mut s = String::new();
    for i in 0..n {
        s += &format!("#define O{i} O{}\n", i + 1);
    }
    s += &format!("#define O{n}");
    s += &" x".repeat(300_000);
    s += "\n";
    for i in 0..n {
        s += &format!("#define G{i}(x) G{}(x)\n", i + 1);
    }
    s += &format!("#define G{n}(x) x\nG0(O0)\n");
    assert!(s.len() > 600_000);
    bounded("wide hide chain", &s, 5.0, 150);
}

/// Arguments are expanded once per invocation, and expansion stops as soon as
/// the budget is gone: D(D(D(x))) and D(D(D(D(x)))) with a 1000-way D took minutes.
#[test]
#[cfg_attr(debug_assertions, ignore = "release-mode bound: cargo test --release")]
fn nested_wide_macro_bounded() {
    let def = format!("#define D(a){}\n", " a".repeat(1000));
    let o = bounded("D(D(D(x)))", &(def.clone() + "D(D(D(x)))\n"), 1.0, 150);
    assert!(o.failed);
    let o = bounded(
        "D(D(D(D(x))))",
        &(def.clone() + "D(D(D(D(x))))\n"),
        1.0,
        150,
    );
    assert!(o.failed);
    let o = bounded("D(D(x))", &(def + "D(D(x))\n"), 1.0, 150);
    assert!(!o.failed);
    assert_eq!(text(&o).split(' ').count(), 1_000_000);
}
