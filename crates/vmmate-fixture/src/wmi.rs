//! WMI enumeration of serial ports, the three ways Windows apps do it:
//! - COM `IWbemLocator` (`WbemLocator`, wbemprox): C/C++ tools, .NET's System.Management;
//! - scripting `SWbemLocator` (wbemdisp): VBScript/PowerShell-style `CreateObject`;
//! - the `winmgmts:` moniker (`GetObject("winmgmts:\\.\root\CIMV2")`, MkParseDisplayName):
//!   a Delphi app and VBA/VB6 tools, reading `Caption` through `Properties_`.
//!
//! Every result is a list of rows, each a list of (property, value as text).

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CreateBindCtx, IMoniker, MkParseDisplayName,
};
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_ALPHABOOL, VT_BSTR, VariantChangeType, VariantClear,
};
use windows::Win32::System::Wmi::{
    ISWbemLocator, ISWbemObject, ISWbemServices, IWbemClassObject, IWbemLocator, SWbemLocator,
    WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_INFINITE, WbemLocator,
};
use windows::core::{BSTR, HSTRING, Interface, PCWSTR};

pub type Rows = Vec<Vec<(String, String)>>;

/// Ports class (`{4D36E978-E325-11CE-BFC1-08002BE10318}`), the query a Delphi app sends.
pub const PNP_PORTS: &str =
    "SELECT * FROM Win32_PnPEntity WHERE ClassGuid=\"{4d36e978-e325-11ce-bfc1-08002be10318}\"";

pub fn init() {
    // SAFETY: plain COM initialisation of this thread (S_FALSE when already done).
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
}

fn text(v: &VARIANT) -> String {
    let mut s = VARIANT::default();
    // SAFETY: both VARIANTs are valid; the result is a BSTR when it succeeds.
    if unsafe { VariantChangeType(&mut s, v, VARIANT_ALPHABOOL, VT_BSTR) }.is_err() {
        return String::new();
    }
    // SAFETY: vt is VT_BSTR after a successful change; s is cleared after the copy.
    unsafe {
        let t = s.Anonymous.Anonymous.Anonymous.bstrVal.to_string();
        let _ = VariantClear(&mut s);
        t
    }
}

fn wbem_get(o: &IWbemClassObject, prop: &str) -> String {
    let mut v = VARIANT::default();
    let name = HSTRING::from(prop);
    // SAFETY: a valid name and an out VARIANT.
    match unsafe { o.Get(PCWSTR(name.as_ptr()), 0, &mut v, None, None) } {
        Ok(()) => {
            let t = text(&v);
            // SAFETY: v was filled by Get.
            let _ = unsafe { VariantClear(&mut v) };
            t
        }
        Err(_) => String::new(),
    }
}

/// COM `IWbemLocator` -> `IWbemServices::ExecQuery` -> `IEnumWbemClassObject::Next`.
pub fn wbem_query(namespace: &str, query: &str, props: &[&str]) -> Result<Rows, String> {
    // SAFETY: COM calls on interfaces this function owns.
    unsafe {
        let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("CoCreateInstance(WbemLocator): {e}"))?;
        let svc = loc
            .ConnectServer(
                &BSTR::from(namespace),
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )
            .map_err(|e| format!("ConnectServer({namespace}): {e}"))?;
        let en = svc
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(query),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .map_err(|e| format!("ExecQuery: {e}"))?;
        let mut rows = Rows::new();
        loop {
            let mut objs = [None];
            let mut n = 0u32;
            let hr = en.Next(WBEM_INFINITE, &mut objs, &mut n);
            if hr.is_err() {
                return Err(format!("Next: {hr:?}"));
            }
            let Some(o) = objs[0].take().filter(|_| n == 1) else {
                break;
            };
            rows.push(
                props
                    .iter()
                    .map(|p| (p.to_string(), wbem_get(&o, p)))
                    .collect(),
            );
        }
        Ok(rows)
    }
}

/// `ISWbemServices::ExecQuery` -> `_NewEnum` (IEnumVARIANT of ISWbemObject) ->
/// `Properties_.Item(name).Value`, as scripting clients walk a result.
fn swbem_rows(
    svc: &ISWbemServices,
    query: &str,
    flags: i32,
    props: &[&str],
) -> Result<Rows, String> {
    // SAFETY: COM calls on interfaces this function owns; VARIANTs from Next hold IDispatch.
    unsafe {
        let set = svc
            .ExecQuery(&BSTR::from(query), &BSTR::from("WQL"), flags, None)
            .map_err(|e| format!("ExecQuery: {e}"))?;
        let en: IEnumVARIANT = set
            ._NewEnum()
            .and_then(|u| u.cast())
            .map_err(|e| format!("_NewEnum: {e}"))?;
        let mut rows = Rows::new();
        loop {
            let mut v = [VARIANT::default()];
            let mut n = 0u32;
            if en.Next(&mut v, &mut n).is_err() || n != 1 {
                break;
            }
            let obj = v[0]
                .Anonymous
                .Anonymous
                .Anonymous
                .pdispVal
                .as_ref()
                .and_then(|d| d.cast::<ISWbemObject>().ok());
            let _ = VariantClear(&mut v[0]);
            let Some(obj) = obj else {
                return Err("an item is not an SWbemObject".into());
            };
            let set = obj.Properties_().map_err(|e| format!("Properties_: {e}"))?;
            rows.push(
                props
                    .iter()
                    .map(|p| {
                        let val = set
                            .Item(&BSTR::from(*p), 0)
                            .and_then(|i| i.Value())
                            .map(|mut v| {
                                let t = text(&v);
                                let _ = VariantClear(&mut v);
                                t
                            })
                            .unwrap_or_default();
                        (p.to_string(), val)
                    })
                    .collect(),
            );
        }
        Ok(rows)
    }
}

/// Scripting: `CreateObject("WbemScripting.SWbemLocator").ConnectServer(".", namespace)`.
pub fn swbem_query(namespace: &str, query: &str, props: &[&str]) -> Result<Rows, String> {
    // SAFETY: COM calls on interfaces this function owns.
    let svc = unsafe {
        let loc: ISWbemLocator = CoCreateInstance(&SWbemLocator, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("CoCreateInstance(SWbemLocator): {e}"))?;
        loc.ConnectServer(
            &BSTR::from("."),
            &BSTR::from(namespace),
            &BSTR::new(),
            &BSTR::new(),
            &BSTR::new(),
            &BSTR::new(),
            0,
            None,
        )
        .map_err(|e| format!("ConnectServer({namespace}): {e}"))?
    };
    // wbemFlagReturnImmediately | wbemFlagForwardOnly, as scripts usually pass.
    swbem_rows(&svc, query, 0x30, props)
}

/// `GetObject("winmgmts:\\.\<namespace>")`: MkParseDisplayName + BindToObject, a Delphi app's way.
pub fn moniker_query(namespace: &str, query: &str, props: &[&str]) -> Result<Rows, String> {
    let name = HSTRING::from(format!("winmgmts:\\\\.\\{namespace}"));
    // SAFETY: COM calls on interfaces this function owns.
    let svc = unsafe {
        let bc = CreateBindCtx(0).map_err(|e| format!("CreateBindCtx: {e}"))?;
        let mut eaten = 0u32;
        let mut mk: Option<IMoniker> = None;
        MkParseDisplayName(&bc, PCWSTR(name.as_ptr()), &mut eaten, &mut mk)
            .map_err(|e| format!("MkParseDisplayName: {e}"))?;
        let mk = mk.ok_or("MkParseDisplayName: no moniker")?;
        mk.BindToObject::<_, _, ISWbemServices>(&bc, None)
            .map_err(|e| format!("BindToObject: {e}"))?
    };
    // A Delphi app passes no flags (a rewindable set).
    swbem_rows(&svc, query, 0, props)
}

/// Rows as `prop=value` text for the report.
pub fn show(rows: &Rows) -> String {
    rows.iter()
        .map(|r| {
            r.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The value of `prop` in `row`.
pub fn get<'a>(row: &'a [(String, String)], prop: &str) -> &'a str {
    row.iter()
        .find(|(k, _)| k == prop)
        .map_or("", |(_, v)| v.as_str())
}
