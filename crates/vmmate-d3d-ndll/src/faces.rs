//! Which faces an object has (W3b, the face slab owner). One 16-byte face per interface pointer
//! that COM needs: interfaces whose vtable is a prefix of another interface of the same object
//! share that interface's face (ID3D11Texture2D1's face also answers ID3D11Resource and
//! ID3D11DeviceChild). Face 0 is the object's identity (QueryInterface(IUnknown) returns it).
//! Computed once from the contract's VTABLES, OBJECTS and OBJECTS9 ([Kind::interfaces]).

use std::sync::OnceLock;

use vmmate_d3d_w64abi::methods::VTABLES;

use crate::table::Kind;

/// One face: its vtable (the root interface, an index into VTABLES) and every interface it answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaceDef {
    pub vtable: u16,
    pub ifaces: Vec<u16>,
}

/// The VTABLES index of an interface name.
pub fn vtable_index(iface: &str) -> Option<u16> {
    VTABLES
        .iter()
        .position(|(n, _)| *n == iface)
        .map(|i| i as u16)
}

fn compute(kind: Kind) -> Vec<FaceDef> {
    let mut ifaces: Vec<u16> = kind
        .interfaces()
        .iter()
        .map(|n| vtable_index(n).expect("every object interface has a vtable"))
        .collect();
    // longest vtable first, so each root is the most derived interface of its chain; on a tie the
    // later OBJECTS entry (the derived one: chains list the base first) is the root
    let order = ifaces.clone();
    let pos = |v: u16| order.iter().position(|&x| x == v).unwrap_or(usize::MAX);
    ifaces.sort_by_key(|&v| {
        (
            std::cmp::Reverse(VTABLES[v as usize].1.len()),
            std::cmp::Reverse(pos(v)),
        )
    });
    let mut out: Vec<FaceDef> = Vec::new();
    for v in ifaces {
        let methods = VTABLES[v as usize].1;
        match out
            .iter_mut()
            .find(|f| VTABLES[f.vtable as usize].1.starts_with(methods))
        {
            Some(f) => f.ifaces.push(v),
            None => out.push(FaceDef {
                vtable: v,
                ifaces: vec![v],
            }),
        }
    }
    // face order: by the first OBJECTS position among the interfaces each face answers
    out.sort_by_key(|f| f.ifaces.iter().map(|&v| pos(v)).min());
    out
}

/// The faces of kind, in face order.
pub fn faces(kind: Kind) -> &'static [FaceDef] {
    static ALL: OnceLock<Vec<Vec<FaceDef>>> = OnceLock::new();
    &ALL.get_or_init(|| Kind::ALL.iter().map(|&k| compute(k)).collect())[kind as usize]
}

/// The face of kind that answers the interface vtable (a VTABLES index). None: not an interface
/// of this kind (QueryInterface returns E_NOINTERFACE).
pub fn face_for(kind: Kind, vtable: u16) -> Option<u32> {
    faces(kind)
        .iter()
        .position(|f| f.ifaces.contains(&vtable))
        .map(|i| i as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(kind: Kind) -> Vec<&'static str> {
        faces(kind)
            .iter()
            .map(|f| VTABLES[f.vtable as usize].0)
            .collect()
    }

    #[test]
    fn faces_follow_the_vtable_chains() {
        assert_eq!(
            names(Kind::Texture2D),
            ["ID3D11Texture2D1", "IDXGIResource1", "IDXGISurface1"]
        );
        assert_eq!(names(Kind::Device), ["ID3D11Device5", "IDXGIDevice4"]);
        assert_eq!(names(Kind::Buffer), ["ID3D11Buffer", "IDXGIResource"]);
        assert_eq!(
            names(Kind::Context),
            ["ID3D11DeviceContext4", "ID3DUserDefinedAnnotation"]
        );
        assert_eq!(names(Kind::Factory), ["IDXGIFactory7"]);
        assert_eq!(names(Kind::SwapChain), ["IDXGISwapChain4"]);
        assert_eq!(names(Kind::Rtv), ["ID3D11RenderTargetView1"]);
        assert_eq!(names(Kind::Device9), ["IDirect3DDevice9Ex"]);
        assert_eq!(names(Kind::SwapChain9), ["IDirect3DSwapChain9Ex"]);
        assert_eq!(names(Kind::CubeTexture9), ["IDirect3DCubeTexture9"]);
        let base = vtable_index("IDirect3DBaseTexture9").unwrap();
        assert_eq!(face_for(Kind::VolumeTexture9, base), Some(0));
        assert_eq!(
            face_for(Kind::Surface9, base),
            None,
            "a surface is no texture"
        );
        let res = vtable_index("IDirect3DResource9").unwrap();
        assert_eq!(
            face_for(Kind::Volume9, res),
            None,
            "a volume is no resource"
        );
        let srv = vtable_index("ID3D11View").unwrap();
        assert_eq!(face_for(Kind::Srv, srv), Some(0));
        let surf = vtable_index("IDXGISurface").unwrap();
        assert_eq!(face_for(Kind::Texture2D, surf), Some(2));
        assert_eq!(
            face_for(Kind::Texture3D, surf),
            None,
            "3D textures are not surfaces"
        );
    }

    #[test]
    fn every_interface_is_on_exactly_one_face() {
        for k in Kind::ALL {
            let f = faces(k);
            assert!(!f.is_empty(), "{k:?}");
            for name in k.interfaces() {
                let v = vtable_index(name).unwrap();
                assert_eq!(
                    f.iter().filter(|d| d.ifaces.contains(&v)).count(),
                    1,
                    "{k:?} {name}"
                );
                let face = &f[face_for(k, v).unwrap() as usize];
                assert!(
                    VTABLES[face.vtable as usize]
                        .1
                        .starts_with(VTABLES[v as usize].1),
                    "{k:?}: {name}'s face vtable must start with its methods"
                );
            }
        }
    }
}
