//! D9N §6f S1: the handler table and its coverage read the contract's class column.
use super::*;

#[test]
fn coverage_reads_the_class_column() {
    let missing = uncovered();
    assert!(
        missing.is_empty(),
        "every Native and Setter row has its handler: {:?}",
        missing
            .iter()
            .map(|m| (m.iface, m.name))
            .collect::<Vec<_>>()
    );
    assert!(
        uncovered_steps().is_empty() && covered(),
        "every private step and forwarded native half is served: {:?}",
        uncovered_steps()
    );
    assert!(
        missing
            .iter()
            .all(|m| matches!(m.class(), Some(Class::Native | Class::Setter)))
    );
    for m in METHODS.iter().filter(|m| m.id >= FIRST9) {
        let served = handler::<Host>(m.iface, m.name).is_some();
        match m.class().expect("every D3D9 row has a class") {
            Class::Shim | Class::I686Only => {
                assert!(!served, "{}::{} is the i686 side's", m.iface, m.name)
            }
            Class::Native | Class::Setter => assert_eq!(
                served,
                !missing.iter().any(|x| x.id == m.id),
                "{}::{}",
                m.iface,
                m.name
            ),
        }
    }
    for name in ["QueryInterface", "AddRef", "Release"] {
        assert!(handler::<Host>("IUnknown", name).is_some());
    }
    assert!(
        covered(),
        "every row is served: the probe takes D3D9 devices (D9N-INT lifted the ACCEPT gate)"
    );
}

#[test]
fn every_row_names_a_contract_method() {
    let served: Vec<&Method> = METHODS
        .iter()
        .filter(|m| handler::<Host>(m.iface, m.name).is_some())
        .collect();
    assert_eq!(
        served
            .iter()
            .filter(|m| m.name == "GetDevice" && m.id >= FIRST9)
            .count(),
        8,
        "the eight GetDevice rows"
    );
    assert!(
        served
            .iter()
            .filter(|m| m.iface != "IUnknown")
            .all(|m| m.id >= FIRST9)
    );
    assert!(private_handler::<Host>(d9::private::DRAIN).is_some());
    assert!(private_handler::<Host>(d9::private::CREATE_CONVERTED_DECL).is_some());
    for id in d9::private::RESET_PREPARE..=d9::private::RESET_FAILED {
        assert!(private_handler::<Host>(id).is_some(), "{id:#x}");
    }
    assert!(private_handler::<Host>(d9::private::PRESENT_COMMIT).is_some());
    assert!(shim_half::<Host>("IDirect3DDevice9", "CreateAdditionalSwapChain").is_some());
}
