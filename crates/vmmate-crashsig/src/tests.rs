//! The corpus: synthetic copies of the report shapes seen in compat-v1 and the launcher
//! passes (no game binaries or app data), and the caps.

use super::*;

/// A winedbg report as engine patch 0195 writes it (CRLF), with the parts a test varies.
fn winedbg(program: &str, exception: &str, backtrace: &[String], modules: &[String]) -> String {
    let mut s = format!(
        "vmmate crash report\r\nProcess: 0120 {program}\r\nRun: -\r\nUnhandled exception: {exception}\r\nRegister dump:\r\n EIP:0045a1b3 ESP:0061fe00\r\nStack dump:\r\n0x0061fe00:  00000000 00000002\r\nBacktrace:\r\n"
    );
    for l in backtrace {
        s.push_str(l);
        s.push_str("\r\n");
    }
    s.push_str("0x0045a1b3 rufus+0x5a1b3: movl 0x2(%eax),%ecx\r\nModules:\r\nModule\tAddress\t\t\tDebug info\tName (3 modules)\r\n");
    for m in modules {
        s.push_str(m);
        s.push_str("\r\n");
    }
    s.push_str("Threads:\r\nprocess  tid      prio    name (all IDs are in hex)\r\n");
    s
}

fn rufus(base: u64, fault: u64) -> String {
    winedbg(
        "C:\\Program Files\\Rufus\\rufus.exe",
        &format!(
            "page fault on read access to {fault:#010x} in 32-bit code ({:#010x}).",
            base + 0x5a1b3
        ),
        &[
            format!(
                "=>0 {:#010x} in rufus (+0x5a1b3) (0x0061fe20)",
                base + 0x5a1b3
            ),
            format!(
                "  1 {:#010x} in rufus (+0x1c2d4) (0x0061fe58)",
                base + 0x1c2d4
            ),
            format!(
                "  2 {:#010x} in user32 (+0x3f00a) (0x0061fea0)",
                0x7a00_0000u64 + 0x3f00a
            ),
            format!(
                "  3 {:#010x} in rufus (+0x1000) (0x0061fef0)",
                base + 0x1000
            ),
        ],
        &[format!(
            "PE\t  {base:x}-  {:x}\tDeferred        rufus",
            base + 0x200000
        )],
    )
}

#[test]
fn rufus_read_of_a_null_field_is_one_signature_across_bases_and_fault_addresses() {
    let a = parse(&rufus(0x400000, 0x2)).expect("a signature");
    assert_eq!(a.kind, Kind::Windows);
    assert_eq!(a.exception, "access_violation");
    assert_eq!(a.detail.as_deref(), Some("read:null"));
    assert_eq!(a.module.as_deref(), Some("rufus"));
    assert_eq!(a.rva, Some(0x5a1b3));
    assert_eq!(a.program.as_deref(), Some("rufus.exe"));
    assert_eq!(a.code.as_deref(), Some("32"));
    assert_eq!(
        a.key(),
        "windows|access_violation:read:null|rufus+0x5a1b3;rufus+0x1c2d4;user32+0x3f00a"
    );
    assert!(a.id().starts_with("cs1-") && a.id().len() == 20);
    // another base (ASLR) and another small offset: the same crash
    let b = parse(&rufus(0x01230000, 0x8)).unwrap();
    assert_eq!(a.id(), b.id());
    // a wild pointer is another bucket
    let c = parse(&rufus(0x400000, 0x0dead000)).unwrap();
    assert_eq!(c.detail.as_deref(), Some("read:other"));
    assert_ne!(a.id(), c.id());
}

#[test]
fn many_bases_and_heap_addresses_keep_the_id() {
    let mut x: u64 = 0x1234_5678_9abc_def0;
    let mut next = || {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        x >> 16
    };
    let want = parse(&rufus(0x400000, 0x10000)).unwrap().id();
    for _ in 0..200 {
        let base = (next() & 0x7fff_0000).max(0x10000);
        let heap = (next() & 0x7fff_fff0) | 0x10000;
        let s = parse(&rufus(base, heap)).unwrap();
        // the faulting pc's own address may land on a heap value by chance: "pc" class
        if s.detail.as_deref() == Some("read:other") {
            assert_eq!(s.id(), want, "base {base:#x} heap {heap:#x}");
        }
    }
}

/// A report in the shape of a launcher crash, with invented addresses.
const UPLAY: &str = "vmmate crash report\nProcess: 0420 C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\UplayWebCore.exe\nRun: -\nUnhandled exception: illegal instruction in wow64 32-bit code (0x68123450).\nRegister dump:\n CS:001b SS:0023 DS:0023 ES:0023 FS:003b GS:0000\n EIP:68123450 ESP:0019f180 EBP:0019f200 EFLAGS:00000202(   - --  I   - - - )\nStack dump:\n0x0019f180:  00000000 00000001 0019f1c0 00000020\nBacktrace:\n=>0 0x68123450 in libcef (+0x123450) (0x0019f200)\n  1 0x68120180 in libcef (+0x120180) (0x0019f280)\n  2 0x68184210 in libcef (+0x184210) (0x0019f2c0)\n  3 0x6819a340 in libcef (+0x19a340) (0x0019f310)\n  4 0x681b2470 in libcef (+0x1b2470) (0x0019f390)\n  5 0x682045a0 in libcef (+0x2045a0) (0x0019f3d0)\n  6 0x6821c6d0 in libcef (+0x21c6d0) (0x0019f400)\n";

#[test]
fn uplay_illegal_instruction_in_libcef() {
    let s = parse(UPLAY).unwrap();
    assert_eq!(s.exception, "illegal_instruction");
    assert_eq!(s.detail, None);
    assert_eq!(s.code.as_deref(), Some("wow64"));
    assert_eq!(s.program.as_deref(), Some("uplaywebcore.exe"));
    assert_eq!(s.module.as_deref(), Some("libcef"));
    assert_eq!(s.rva, Some(0x123450));
    assert_eq!(s.frames.len(), MAX_FRAMES);
    assert_eq!(
        s.key(),
        "windows|illegal_instruction|libcef+0x123450;libcef+0x120180;libcef+0x184210"
    );
}

fn ffxv(base: u64) -> String {
    format!(
        "vmmate crash report\r\nProcess: 01a4 C:\\Games\\FINAL FANTASY XV\\ffxv_s.exe\r\nRun: r-7\r\nUnhandled exception: page fault on read access to 0x0000000000000008 in 64-bit code ({:#018x}).\r\nRegister dump:\r\n pc:{:016x} sp:000000000011f9a0\r\nx64 view (x64 process under the x86 emulator: ARM64EC mapping of the registers above):\r\n rip:{:016x}\r\nBacktrace:\r\n=>0 {:#018x} in ffxv_s (+0xa1b2c3) (0x000000000011f9a0)\r\n  1 {:#018x} in ffxv_s (+0x77) (0x000000000011fa00)\r\n",
        base + 0xa1b2c3,
        base + 0xa1b2c3,
        base + 0xa1b2c3,
        base + 0xa1b2c3,
        base + 0x77
    )
}

#[test]
fn ffxv_under_the_emulator_keys_on_the_faulting_frame_alone() {
    let a = parse(&ffxv(0x1_4000_0000)).unwrap();
    assert_eq!(a.detail.as_deref(), Some("read:null"));
    assert_eq!(a.code.as_deref(), Some("64"));
    assert_eq!(a.program.as_deref(), Some("ffxv_s.exe"));
    assert_eq!(
        a.key(),
        "windows|access_violation:read:null|ffxv_s+0xa1b2c3"
    );
    assert_eq!(a.frames.len(), 2, "the frames are still reported");
    assert_eq!(parse(&ffxv(0x7ff6_1000_0000)).unwrap().id(), a.id());
}

const TREESIZE_WINEDBG: &str = "vmmate crash report\nProcess: 0230 C:\\Program Files\\JAM Software\\TreeSize Free\\TreeSizeFree.exe\nRun: -\nUnhandled exception: 0x0eedfade in 32-bit code (0x7b00f123).\nBacktrace:\n=>0 0x7b00f123 RaiseException+0x63() in kernelbase (0x0019f4a0)\n  1 0x00409abc in treesizefree (+0x9abc) (0x0019f4f8)\n  2 0x0040a001 in treesizefree (+0xa001) (0x0019f520)\n";

#[test]
fn treesize_delphi_exception_names_the_thrower_not_raiseexception() {
    let s = parse(TREESIZE_WINEDBG).unwrap();
    assert_eq!(s.exception, "delphi");
    assert_eq!(s.module.as_deref(), Some("treesizefree"));
    assert_eq!(s.rva, Some(0x9abc));
    assert_eq!(
        s.key(),
        "windows|delphi|treesizefree+0x9abc;treesizefree+0xa001"
    );
}

const MADEXCEPT: &str = "date/time          : 2026-10-30, 11:02:13, 456ms\ncomputer name      : VMMATE\nexecutable         : TreeSizeFree.exe\nexception class    : EInvalidPointer\nexception message  : Invalid pointer operation.\n\nmain thread ($1a2c):\n0040a1b2 +0e TreeSizeFree.exe System           12   +0 @FreeMem\n0040c3d4 +24 TreeSizeFree.exe System.SysUtils 200   +3 TObject.Free\n00512345 +10 TreeSizeFree.exe\n\nthread $1b00:\n77001234 +00 ntdll.dll\n";

#[test]
fn madexcept_bug_report_keys_on_class_and_unit_functions() {
    let s = parse(MADEXCEPT).unwrap();
    assert_eq!(s.kind, Kind::Delphi);
    assert_eq!(s.exception, "EInvalidPointer");
    assert_eq!(
        s.frame_tokens(),
        vec![
            "treesizefree!System.@FreeMem",
            "treesizefree!System.SysUtils.TObject.Free",
            "treesizefree"
        ]
    );
    assert_eq!(s.rva, None, "absolute addresses never reach the key");
}

const HANDBRAKE: &str = "Unhandled exception. System.TypeInitializationException: The type initializer for 'HandBrake.Interop.Interop.HbFunctions' threw an exception.\n ---> System.DllNotFoundException: Unable to load DLL 'hb.dll' or one of its dependencies: The specified module could not be found. (0x8007007E)\n   at HandBrake.Interop.Interop.HbFunctions.hb_global_init()\n   at HandBrake.Interop.Interop.HbFunctions..cctor() in D:\\a\\HandBrake\\win\\CS\\HbFunctions.cs:line 31\n   --- End of inner exception stack trace ---\n   at HandBrake.App.OnStartup(StartupEventArgs e)\n";

#[test]
fn handbrake_dotnet_type_inner_type_and_frames() {
    let s = parse(HANDBRAKE).unwrap();
    assert_eq!(s.kind, Kind::Dotnet);
    assert_eq!(s.exception, "System.TypeInitializationException");
    assert_eq!(s.detail.as_deref(), Some("System.DllNotFoundException"));
    assert_eq!(
        s.frame_tokens(),
        vec![
            "clr!HandBrake.Interop.Interop.HbFunctions.hb_global_init",
            "clr!HandBrake.Interop.Interop.HbFunctions..cctor"
        ]
    );
    // the .NET Framework spelling, one line of program output before it
    let fw = format!(
        "starting\nUnhandled Exception: {}",
        HANDBRAKE.trim_start_matches("Unhandled exception. ")
    );
    assert_eq!(parse(&fw).unwrap().id(), s.id());
}

#[test]
fn handbrake_clr_exception_through_winedbg() {
    let r = "vmmate crash report\nProcess: 0300 C:\\Program Files\\HandBrake\\HandBrake.exe\nRun: -\nUnhandled exception: 0xe0434352 in 64-bit code (0x000000017000a1b2).\nBacktrace:\n=>0 0x000000017000a1b2 RaiseException+0x82() in kernelbase (0x000000000011f000)\n  1 0x00000001800c0ffe in coreclr (+0xc0ffe) (0x000000000011f100)\n";
    let s = parse(r).unwrap();
    assert_eq!(s.exception, "clr");
    assert_eq!(s.key(), "windows|clr|coreclr+0xc0ffe");
}

const TEMURIN: &str = "#\n# A fatal error has been detected by the Java Runtime Environment:\n#\n#  EXCEPTION_ACCESS_VIOLATION (0xc0000005) at pc=0x00007ffd1a2b3c4d, pid=4321, tid=8765\n#\n# JRE version: OpenJDK Runtime Environment Temurin-21.0.5+11 (21.0.5+11) (build 21.0.5+11-LTS)\n# Java VM: OpenJDK 64-Bit Server VM Temurin-21.0.5+11 (21.0.5+11-LTS, mixed mode, sharing, tiered, compressed oops, compressed class ptrs, g1 gc, windows-amd64)\n# Problematic frame:\n# V  [jvm.dll+0x3a1b2c]\n#\n# No core dump will be written.\n";

#[test]
fn temurin_hs_err_header() {
    let s = parse(TEMURIN).unwrap();
    assert_eq!(s.kind, Kind::Java);
    assert_eq!(s.exception, "access_violation");
    assert_eq!(s.key(), "java|access_violation|jvm+0x3a1b2c");
    let ie = TEMURIN
        .replace(
            "#  EXCEPTION_ACCESS_VIOLATION (0xc0000005) at pc=0x00007ffd1a2b3c4d, pid=4321, tid=8765",
            "#  Internal Error (g1HeapRegion.cpp:123), pid=4321, tid=8765",
        )
        .replace("# V  [jvm.dll+0x3a1b2c]", "# V  [jvm.dll+0x3a1b2c]  G1HeapRegion::verify()+0x1c");
    let s = parse(&ie).unwrap();
    assert_eq!(s.exception, "internal_error");
    assert_eq!(s.detail.as_deref(), Some("g1HeapRegion.cpp"));
    assert_eq!(
        s.key(),
        "java|internal_error:g1HeapRegion.cpp|jvm!G1HeapRegion::verify"
    );
    let jf = TEMURIN.replace(
        "# V  [jvm.dll+0x3a1b2c]",
        "# j  java.lang.Object.wait(J)V+0",
    );
    assert_eq!(
        parse(&jf).unwrap().key(),
        "java|access_violation|java!java.lang.Object.wait"
    );
}

#[test]
fn unimplemented_function_is_a_stub_with_its_name() {
    let r = "vmmate crash report\nProcess: 0400 C:\\x\\app.exe\nRun: -\nUnhandled exception: unimplemented function msvcp140.dll.?_Xbad_function_call@std@@YAXXZ called in 64-bit code (0x000000017000abcd).\nBacktrace:\n=>0 0x000000017000abcd RaiseException+0x5c() in kernelbase (0x000000000011f000)\n  1 0x0000000140001234 in app (+0x1234) (0x000000000011f080)\n";
    let s = parse(r).unwrap();
    assert_eq!(s.exception, "stub");
    assert_eq!(
        s.detail.as_deref(),
        Some("msvcp140.dll.?_Xbad_function_call@std@@YAXXZ")
    );
    assert_eq!(s.module.as_deref(), Some("app"));
}

#[test]
fn symbols_win_over_rvas_and_a_hardware_fault_in_ntdll_stays_there() {
    let r = "vmmate crash report\nProcess: 0400 C:\\x\\app.exe\nRun: -\nUnhandled exception: page fault on write access to 0x00000000 in 32-bit code (0x7bc4a1b2).\nBacktrace:\n=>0 0x7bc4a1b2 RtlEnterCriticalSection+0x12(crit=0x00000000) [Z:\\src\\dlls\\ntdll\\sync.c:123] in ntdll (0x0019f000)\n  1 0x00401234 in app (+0x1234) (0x0019f080)\n";
    let s = parse(r).unwrap();
    assert_eq!(s.detail.as_deref(), Some("write:null"));
    assert_eq!(s.module.as_deref(), Some("ntdll"));
    assert_eq!(
        s.key(),
        "windows|access_violation:write:null|ntdll!RtlEnterCriticalSection;app+0x1234"
    );
}

#[test]
fn a_jump_to_garbage_is_the_pc_class() {
    let r = "vmmate crash report\nProcess: 0400 C:\\x\\app.exe\nRun: -\nUnhandled exception: page fault on execute access to 0x41414141 in 32-bit code (0x41414141).\nBacktrace:\n=>0 0x41414141 (0x0019f000)\n  1 0x00401234 in app (+0x1234) (0x0019f080)\n";
    let s = parse(r).unwrap();
    assert_eq!(s.detail.as_deref(), Some("execute:pc"));
    assert_eq!(s.frames[0].module, "?");
    assert_eq!(s.module, None, "an unknown first frame names no module");
    assert_eq!(s.key(), "windows|access_violation:execute:pc|?;app+0x1234");
}

#[test]
fn rvas_come_from_the_modules_table_when_a_frame_prints_none() {
    let r = "vmmate crash report\nProcess: 0400 C:\\x\\app.exe\nRun: -\nUnhandled exception: divide by zero in 32-bit code (0x10003456).\nBacktrace:\n=>0 0x10003456 in plugin (0x0019f000)\nModules:\nModule\tAddress\t\t\tDebug info\tName (2 modules)\nPE\t  400000-  4d6000\tDeferred        app\nPE\t10000000-10080000\tDeferred        plugin\n";
    let s = parse(r).unwrap();
    assert_eq!(s.exception, "int_divide_by_zero");
    assert_eq!(s.key(), "windows|int_divide_by_zero|plugin+0x3456");
    // no backtrace at all: the pc in the table
    let nb = r.replace("Backtrace:\n=>0 0x10003456 in plugin (0x0019f000)\n", "");
    let s = parse(&nb).unwrap();
    assert!(s.frames.is_empty());
    assert_eq!(s.key(), "windows|int_divide_by_zero|plugin+0x3456");
}

#[test]
fn exception_names_and_codes() {
    for (what, want) in [
        ("stack overflow", "stack_overflow"),
        ("privileged instruction", "privileged_instruction"),
        ("0xc0000409", "stack_buffer_overrun"),
        ("0xc0000374", "heap_corruption"),
        ("0xe06d7363", "cxx"),
        ("0x12345678", "0x12345678"),
        (
            "C++ exception(object = 0x00af1234, type = 0x00b0aaaa)",
            "cxx",
        ),
        ("invalid float operation", "float_invalid_float_operation"),
        ("floating point overflow", "floating_point_overflow"),
        ("something new", "something_new"),
    ] {
        let r = format!(
            "vmmate crash report\nProcess: 0400 C:\\x\\a.exe\nRun: -\nUnhandled exception: {what} in 32-bit code (0x00401000).\n"
        );
        assert_eq!(parse(&r).unwrap().exception, want, "{what}");
    }
}

/// The environment host's report (hostcrash.rs report()).
const HOST: &str = "vmmate host crash report\nProcess: 4d2 C:\\apps\\game.exe\nRun: r-1\nHost exception: EXC_CRASH (type 10), signal 11 SIGSEGV, original exception 1, codes 0xb000000 0x0\nExecutable: /Applications/vmmate.app/Contents/Resources/engine/bin/wine\nArguments: wine C:\\apps\\game.exe\n(caught by the environment host instead of macOS's crash reporter: no dialog, no .ips)\n\nCrashed thread:\n  pc 0x1001234 lr 0x1005678 sp 0x16fdff000 fp 0x16fdff010  x0 0x0 x1 0x1 x2 0x2\n    0 0x0000000101001234 ntdll.so + 0x1234\n    1 0x0000000101005678 ntdll.so + 0x5678 (lr)\n    2 0x0000000187654321 ?\n\nThread 0 (crashed):\n";

#[test]
fn host_crash_report() {
    let s = parse(HOST).unwrap();
    assert_eq!(s.kind, Kind::Host);
    assert_eq!(s.exception, "SIGSEGV");
    assert_eq!(s.program.as_deref(), Some("game.exe"));
    assert_eq!(s.key(), "host|SIGSEGV|ntdll+0x1234;ntdll+0x5678;?");
}

#[test]
fn text_that_is_no_report_has_no_signature() {
    assert_eq!(parse(""), None);
    assert_eq!(parse("hello\nworld\n"), None);
    assert_eq!(parse("vmmate crash report\nProcess: 1 x.exe\n"), None);
    assert_eq!(parse("Unhandled exception. not a type\n"), None);
    assert_eq!(parse("exception class : \n"), None);
}

#[test]
fn caps_hold_on_hostile_input() {
    // a huge line, a huge backtrace, multibyte text cut mid-character, a giant modules table
    let mut r =
        String::from("vmmate crash report\nProcess: 1 C:\\a.exe\nRun: -\nUnhandled exception: ");
    r.push_str(&"\u{e9}".repeat(MAX_LINE));
    r.push_str(" in 32-bit code (0x00401000).\nBacktrace:\n");
    for i in 0..10_000u64 {
        r.push_str(&format!(
            "  {i} {:#010x} in {} (+0x{i:x}) (0x0)\n",
            0x400000 + i,
            "m".repeat(300)
        ));
    }
    r.push_str("Modules:\n");
    for i in 0..5_000u64 {
        r.push_str(&format!(
            "PE\t{:x}-{:x}\tDeferred\tmod{i}\n",
            i << 20,
            (i << 20) + 0x1000
        ));
    }
    let s = parse(&r).expect("still parses");
    assert!(s.frames.len() <= MAX_FRAMES);
    assert!(s.frames.iter().all(|f| f.module.len() <= MAX_MODULE));
    assert!(s.exception.len() <= MAX_SYMBOL);
    assert!(s.key().len() < 1024);
    // over MAX_INPUT: the cut lands on a character boundary
    let big = format!("{}{}", "\u{1f600}".repeat(MAX_INPUT / 4 + 3), "x");
    assert_eq!(parse(&big), None);
    // names are reduced to the safe set
    assert_eq!(module_name("C:\\x\\My\u{202e}Evil Lib.DLL"), "my_evil_lib");
    assert_eq!(module_name("<unknown>"), "?");
    assert_eq!(symbol_name("a\u{0}b\nc+0x10(x)").as_deref(), Some("a_b_c"));
}

#[test]
fn serialises_without_empty_fields() {
    let s = parse(UPLAY).unwrap();
    let j = format!("{:?}", s.frames[0]);
    assert!(j.contains("libcef"));
    assert_eq!(Kind::parse(s.kind.text()), Some(s.kind));
    assert_eq!(Kind::parse("other"), None);
}

/// Writes the corpus shapes as fuzz seeds into $VMMATE_CRASHSIG_EMIT (fuzz/run-fuzz.sh); a no-op
/// without it.
#[test]
fn emit_seeds() {
    let Some(dir) = std::env::var_os("VMMATE_CRASHSIG_EMIT") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let all = [
        rufus(0x400000, 0x2),
        UPLAY.to_string(),
        ffxv(0x1_4000_0000),
        TREESIZE_WINEDBG.to_string(),
        MADEXCEPT.to_string(),
        HANDBRAKE.to_string(),
        TEMURIN.to_string(),
        HOST.to_string(),
    ];
    for (i, s) in all.iter().enumerate() {
        std::fs::write(dir.join(format!("seed-{i}.txt")), s).unwrap();
    }
}

#[test]
fn prefixed_names_stay_within_the_cap() {
    let long = "x".repeat(400);
    let host = HOST.replace("signal 11 SIGSEGV", &format!("signal {long}"));
    assert!(parse(&host).unwrap().exception.len() <= MAX_SYMBOL);
    let r = format!(
        "vmmate crash report\nProcess: 1 a.exe\nRun: -\nUnhandled exception: {long} float in 32-bit code (0x1).\n"
    );
    assert!(parse(&r).unwrap().exception.len() <= MAX_SYMBOL);
}

#[test]
fn paths_never_reach_the_key() {
    for (path, user) in [
        (
            "d:\\a\\jdk17u\\jdk17u\\src\\hotspot\\share\\gc\\g1\\g1HeapRegion.cpp:123",
            "jdk17u",
        ),
        (
            "/Users/anna/src/jdk/src/hotspot/share/gc/g1/g1HeapRegion.cpp:123",
            "anna",
        ),
        ("d:/a/jdk/src/g1HeapRegion.cpp", "jdk"),
    ] {
        let t = TEMURIN.replace(
            "#  EXCEPTION_ACCESS_VIOLATION (0xc0000005) at pc=0x00007ffd1a2b3c4d, pid=4321, tid=8765",
            &format!("#  Internal Error ({path}), pid=4321, tid=8765"),
        );
        let s = parse(&t).unwrap();
        assert_eq!(s.detail.as_deref(), Some("g1HeapRegion.cpp"), "{path}");
        assert!(!s.key().contains(user), "{}", s.key());
    }
    let other = TEMURIN.replace(
        "#  EXCEPTION_ACCESS_VIOLATION (0xc0000005) at pc=0x00007ffd1a2b3c4d, pid=4321, tid=8765",
        "#  Internal Error (d:\\a\\src\\os_windows.cpp:9), pid=1, tid=2",
    );
    assert_eq!(
        parse(&other).unwrap().detail.as_deref(),
        Some("os_windows.cpp")
    );
    let stub = "vmmate crash report\nProcess: 1 a.exe\nRun: -\nUnhandled exception: unimplemented function C:\\Users\\anna\\foo.dll.Bar called in 64-bit code (0x1).\n";
    let s = parse(stub).unwrap();
    assert_eq!(s.detail.as_deref(), Some("foo.dll.Bar"));
    assert!(!s.key().contains("anna"));
}
