use super::*;

fn parse(s: &str) -> Guid {
    let h: String = s.chars().filter(|c| *c != '-').collect();
    let b = |i: usize, n: usize| u64::from_str_radix(&h[i..i + n], 16).unwrap();
    let mut d4 = [0u8; 8];
    for (k, x) in d4.iter_mut().enumerate() {
        *x = b(16 + 2 * k, 2) as u8;
    }
    Guid::new(b(0, 8) as u32, b(8, 4) as u16, b(12, 4) as u16, d4)
}

#[test]
fn iids_match_the_sdk_strings() {
    // the strings as the Windows SDK metadata writes them
    let want = [
        "9a7d4b65-5e8f-4fc7-a2e5-7f6925cb8b53",
        "f7aad08d-0840-46f2-b5d8-cad47693a095",
        "daad9948-36f1-41a7-9188-bc263e0dcb72",
        "711f3117-1afd-4313-978c-9bb6e1b864a7",
        "0847e909-53cd-4e4f-832e-57d180f6e447",
        "b8575330-1298-4ee2-80ee-7f659c5d2782",
        "1aa79035-cc71-4b2e-80a6-c7041d8579a7",
        "a7d7d07e-2e66-4093-aed5-e093ed87b3bb",
    ];
    for ((_, g), w) in IIDS.iter().zip(want) {
        assert_eq!(*g, parse(w), "{w}");
    }
    assert_eq!(
        IID_IAGILEOBJECT,
        parse("94ea2b94-e9cc-49e0-c0ff-ee64ca8f5b90")
    );
    assert_eq!(
        IID_IINSPECTABLE,
        parse("af86e2e0-b12d-4c6a-9c5a-d7aa65101e90")
    );
    assert_eq!(
        IID_IACTIVATIONFACTORY,
        parse("00000035-0000-0000-c000-000000000046")
    );
}

#[test]
fn qi_dispatch() {
    assert_eq!(qi(&IID_IUNKNOWN), Qi::Primary);
    assert_eq!(qi(&IID_IINSPECTABLE), Qi::Primary);
    assert_eq!(qi(&IID_IAGILEOBJECT), Qi::Primary);
    for (i, (_, g)) in IIDS.iter().enumerate() {
        assert_eq!(qi(g), Qi::Iface(i));
    }
    // IPackageManager4 is not served (unverified IID), nor IMarshal
    assert_eq!(qi(&parse("3c719963-bab6-46bf-8ff7-da4719230ae6")), Qi::No);
    assert_eq!(qi(&parse("00000003-0000-0000-c000-000000000046")), Qi::No);
}

#[test]
fn serves_only_package_manager() {
    let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    // the i386 face serves nothing itself (lib.rs: serves), so Wine's DLL takes every class
    assert_eq!(serves(&w(CLASS_NAME)), cfg!(not(target_arch = "x86")));
    assert!(!serves(&w("Windows.Management.Deployment.PackageManagerX")));
    assert!(!serves(&w("windows.management.deployment.packagemanager")));
    assert!(!serves(&[]));
}

#[test]
fn find_by_name_publisher_checks() {
    const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
    assert_eq!(find_by_name_publisher_hr(false, false, true), E_INVALIDARG);
    assert_eq!(find_by_name_publisher_hr(true, false, true), E_INVALIDARG);
    assert_eq!(find_by_name_publisher_hr(false, true, true), E_INVALIDARG);
    assert_eq!(
        find_by_name_publisher_hr(true, true, true),
        0x8000_4001_u32 as i32
    );
    assert_eq!(
        find_by_name_publisher_hr(true, true, false),
        0x8000_4003_u32 as i32
    );
}

#[test]
fn out_arg_table_is_consistent() {
    // the vtables com.rs builds typed stubs for: IPackageManager (0), 2 (1), 6 (4)
    for (i, row) in OUT_ARG.iter().enumerate() {
        assert!(
            row.len() <= 16,
            "row {i} longer than typed_vtbl's 16 methods"
        );
        assert!(
            row.iter().all(|&k| k <= 5),
            "row {i}: typed stubs exist for positions 1..=5"
        );
        if row.iter().any(|&k| k != 0) {
            assert!([0, 1, 4].contains(&i), "row {i} has no typed vtable");
        }
    }
    assert_eq!(OUT_ARG[0].len(), 16);
    assert_eq!(OUT_ARG[1].len(), 10);
    // FindPackagesByNamePublisher(name, publisher, out)
    assert_eq!(out_arg(0, PM1_FIND_BY_NAME_PUBLISHER), 3);
    // SetPackageState has no out pointer
    assert_eq!(out_arg(0, 10), 0);
    // ProvisionPackageForAllUsersAsync(familyName, op)
    assert_eq!(out_arg(4, 0), 2);
    assert_eq!(out_arg(4, 1), 0);
    assert_eq!(out_arg(99, 0), 0);
}
