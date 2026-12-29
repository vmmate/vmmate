//! The exports this DLL does not implement are forwarders to Wine's coremessaging, installed
//! beside it as coremessaging_wine.dll (per-export fallback): a module definition file with
//! one `name=coremessaging_wine.name` line each, linked into the DLL. The list is Wine's
//! coremessaging.spec less the three entries implemented here (CreateDispatcherQueueController,
//! DllGetActivationFactory, DllCanUnloadNow).

const FORWARDED: &[&str] = &[
    "CoreUICallComputeMaximumMessageSize",
    "CoreUICallCreateConversationHost",
    "CoreUICallCreateEndpointHost",
    "CoreUICallCreateEndpointHostWithSendPriority",
    "CoreUICallGetAddressOfParameterInBuffer",
    "CoreUICallReceive",
    "CoreUICallSend",
    "CoreUICallSendVaList",
    "CoreUIConfigureTestHost",
    "CoreUIConfigureUserIntegration",
    "CoreUICreate",
    "CoreUICreateAnonymousStream",
    "CoreUICreateEx",
    "CoreUIInitializeTestService",
    "CoreUIOpenExisting",
    "CoreUIRouteToTestRegistrar",
    "CoreUIUninitializeTestService",
    "CreateDispatcherQueueForCurrentThread",
    "DllGetClassObject",
    "GetDispatcherQueueForCurrentThread",
    "MsgBlobCreateShared",
    "MsgBlobCreateStack",
    "MsgBufferShare",
    "MsgRelease",
    "MsgStringCreateShared",
    "MsgStringCreateStack",
    "ServiceMain",
    "SvchostPushServiceGlobals",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("-windows-") {
        return;
    }
    let mut def = String::from("EXPORTS\n");
    for n in FORWARDED {
        def.push_str(&format!("  {n}=coremessaging_wine.{n}\n"));
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("forward.def");
    std::fs::write(&out, def).unwrap();
    println!("cargo:rustc-cdylib-link-arg={}", out.display());
}
