#!/usr/bin/env python3
"""gen-vkdrv.py: crates/vmmate-vkdrv/src/registry.rs, the facts the Vulkan interposer takes from Khronos' registries
(block VKF1, docs/designs/gl43-plan.md §5.1a).

Inputs, both sha256-pinned and cached under ~/.vmmate/cache (fetched when missing):
  vk.xml 1.4.335                   through scripts/gen-vkrec.py's vk_xml() (Wine 11.0's VK_XML_VERSION)
  spirv.core.grammar.json          SPIRV-Headers vulkan-sdk-1.4.335.0

Output (crates/vmmate-vkdrv/src/registry.rs):
  STYPE_*, DYN_*                   the VkStructureType and VkDynamicState values the interposer reads
  SIZE_*                           LP64 sizes of the structs it declares itself (vk.rs asserts them)
  CHAIN_SIZES                      (sType, size) of every struct that extends VkDeviceCreateInfo or
                                   VkPipelineRasterizationStateCreateInfo, sorted: the chain copier copies
                                   only what this table sizes
  SPIRV_OPS                        (opcode, flags) of every SPIR-V instruction, sorted: has a result type,
                                   has a result id, atomic, image read, harmless without a result

  scripts/gen-vkdrv.py             write registry.rs
  scripts/gen-vkdrv.py --check     regenerate in memory, exit 1 if the committed file differs
"""
import hashlib
import importlib.util
import json
import os
import sys
import urllib.request
import xml.etree.ElementTree as ET
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "crates", "vmmate-vkdrv", "src", "registry.rs")
CACHE = os.path.expanduser(os.environ.get("VMMATE_SCRIPT_CACHE", "~/.vmmate/cache"))
SPIRV_TAG = "vulkan-sdk-1.4.335.0"
SPIRV_SHA = "2768cbed9533c61dc9fe06e3a85b0c3533352a8c5f3d627302fb2678db880f71"

STYPES = [
    "VK_STRUCTURE_TYPE_APPLICATION_INFO",
    "VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2",
    "VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT",
    "VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROVOKING_VERTEX_PROPERTIES_EXT",
    "VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_GRAPHICS_PIPELINE_LIBRARY_FEATURES_EXT",
    "VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_FEATURES_EXT",
    "VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_PROVOKING_VERTEX_STATE_CREATE_INFO_EXT",
    "VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO",
    "VK_STRUCTURE_TYPE_PIPELINE_LIBRARY_CREATE_INFO_KHR",
    "VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_LIBRARY_CREATE_INFO_EXT",
    "VK_STRUCTURE_TYPE_IMAGE_VIEW_USAGE_CREATE_INFO",
]
DYNAMIC = [
    "VK_DYNAMIC_STATE_PRIMITIVE_TOPOLOGY",
    "VK_DYNAMIC_STATE_VERTEX_INPUT_EXT",
    "VK_DYNAMIC_STATE_VERTEX_INPUT_BINDING_STRIDE",
    "VK_DYNAMIC_STATE_RASTERIZER_DISCARD_ENABLE",
    "VK_DYNAMIC_STATE_LOGIC_OP_EXT",
    "VK_DYNAMIC_STATE_LOGIC_OP_ENABLE_EXT",
    "VK_DYNAMIC_STATE_PROVOKING_VERTEX_MODE_EXT",
]
SIZES = [
    "VkApplicationInfo", "VkInstanceCreateInfo", "VkPhysicalDeviceFeatures", "VkPhysicalDeviceFeatures2",
    "VkPhysicalDeviceProvokingVertexFeaturesEXT", "VkPhysicalDeviceProvokingVertexPropertiesEXT",
    "VkExtensionProperties", "VkDeviceCreateInfo",
    "VkShaderModuleCreateInfo", "VkPipelineShaderStageCreateInfo", "VkGraphicsPipelineCreateInfo",
    "VkPipelineVertexInputStateCreateInfo", "VkVertexInputBindingDescription",
    "VkVertexInputAttributeDescription", "VkPipelineInputAssemblyStateCreateInfo",
    "VkPipelineRasterizationStateCreateInfo", "VkPipelineRasterizationProvokingVertexStateCreateInfoEXT",
    "VkPipelineColorBlendStateCreateInfo", "VkPipelineDynamicStateCreateInfo",
    "VkImageViewCreateInfo", "VkRenderingInfo", "VkRenderingAttachmentInfo",
]
CHAIN_PARENTS = ["VkDeviceCreateInfo", "VkPipelineRasterizationStateCreateInfo"]
HARMLESS = {
    "OpNop", "OpSourceContinued", "OpSource", "OpSourceExtension", "OpName", "OpMemberName", "OpLine",
    "OpNoLine", "OpModuleProcessed", "OpExtension", "OpCapability", "OpMemoryModel", "OpEntryPoint",
    "OpExecutionMode", "OpExecutionModeId", "OpDecorate", "OpMemberDecorate", "OpDecorateId",
    "OpDecorateString", "OpMemberDecorateString", "OpGroupDecorate", "OpGroupMemberDecorate",
    "OpTypeForwardPointer", "OpFunctionEnd", "OpBranch", "OpBranchConditional", "OpSwitch", "OpReturn",
    "OpReturnValue", "OpSelectionMerge", "OpLoopMerge", "OpKill", "OpUnreachable", "OpTerminateInvocation",
    "OpDemoteToHelperInvocation", "OpMemoryBarrier", "OpControlBarrier", "OpLifetimeStart", "OpLifetimeStop",
    "OpAssumeTrueKHR", "OpBeginInvocationInterlockEXT", "OpEndInvocationInterlockEXT",
}


# Instructions whose result is a function of their operands only (same operands, same result in every
# invocation): the provoking-vertex proof unions their operands' taint. Every other instruction with a
# result (group and subgroup operations, derivatives, clocks, ray queries, vendor extensions, ...) counts
# as per-vertex, and every other instruction without a result as a write to memory.
PURE_CLASSES = {
    "Arithmetic", "Bit", "Relational_and_Logical", "Composite", "Conversion", "Constant-Creation",
    "Type-Declaration", "Annotation", "Debug", "Mode-Setting", "Control-Flow",
}
PURE_NAMES = {
    "OpFunction", "OpFunctionParameter", "OpFunctionEnd", "OpFunctionCall",
    "OpExtInstImport", "OpExtension", "OpNop", "OpUndef", "OpAssumeTrueKHR", "OpExpectKHR",
    "OpVariable", "OpLoad", "OpStore", "OpCopyMemory", "OpCopyMemorySized", "OpAccessChain",
    "OpInBoundsAccessChain", "OpPtrAccessChain", "OpInBoundsPtrAccessChain", "OpArrayLength", "OpPtrEqual",
    "OpPtrNotEqual", "OpPtrDiff",
    "OpSampledImage", "OpImage", "OpImageSampleImplicitLod", "OpImageSampleExplicitLod",
    "OpImageSampleDrefImplicitLod", "OpImageSampleDrefExplicitLod", "OpImageSampleProjImplicitLod",
    "OpImageSampleProjExplicitLod", "OpImageSampleProjDrefImplicitLod", "OpImageSampleProjDrefExplicitLod",
    "OpImageFetch", "OpImageGather", "OpImageDrefGather", "OpImageRead", "OpImageQueryFormat",
    "OpImageQueryOrder", "OpImageQuerySizeLod", "OpImageQuerySize", "OpImageQueryLod", "OpImageQueryLevels",
    "OpImageQuerySamples",
}


def die(msg):
    sys.exit(f"gen-vkdrv: {msg}")


def genvkrec():
    spec = importlib.util.spec_from_file_location("gen_vkrec", os.path.join(ROOT, "scripts", "gen-vkrec.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def grammar():
    path = os.path.join(CACHE, f"spirv-grammar-{SPIRV_TAG}.json")
    if not os.path.isfile(path):
        os.makedirs(CACHE, exist_ok=True)
        url = f"https://raw.githubusercontent.com/KhronosGroup/SPIRV-Headers/{SPIRV_TAG}/include/spirv/unified1/spirv.core.grammar.json"
        data = urllib.request.urlopen(url, timeout=60).read()
        if hashlib.sha256(data).hexdigest() != SPIRV_SHA:
            die(f"{url}: sha256 mismatch")
        open(path + ".part", "wb").write(data)
        os.replace(path + ".part", path)
    data = open(path, "rb").read()
    h = hashlib.sha256(data).hexdigest()
    if h != SPIRV_SHA:
        die(f"{path}: sha256 {h}, pinned {SPIRV_SHA}")
    return json.loads(data)


def enum_values(xml_path, enum_name, wanted):
    """Values of the named members of one enum, core or added by an extension or feature."""
    root = ET.parse(xml_path).getroot()
    out = {}
    for enums in root.findall("enums"):
        if enums.get("name") == enum_name:
            for e in enums.findall("enum"):
                if e.get("value") is not None:
                    out[e.get("name")] = int(e.get("value"), 0)
    aliases = []
    for ext in list(root.iter("extension")) + list(root.iter("feature")):
        number = ext.get("number") if ext.tag == "extension" else None
        for e in ext.iter("enum"):
            if e.get("extends") != enum_name:
                continue
            if e.get("alias"):
                aliases.append((e.get("name"), e.get("alias")))
            elif e.get("value") is not None:
                out.setdefault(e.get("name"), int(e.get("value"), 0))
            elif e.get("offset") is not None:
                v = 1000000000 + (int(e.get("extnumber") or number) - 1) * 1000 + int(e.get("offset"))
                out.setdefault(e.get("name"), -v if e.get("dir") == "-" else v)
    for n, a in aliases:
        if a in out:
            out.setdefault(n, out[a])
    missing = [w for w in wanted if w not in out]
    if missing:
        die(f"{enum_name}: not in vk.xml: {missing}")
    return {w: out[w] for w in wanted}


def generate():
    g = genvkrec()
    xml = g.vk_xml()
    reg = g.Registry(xml)
    lay = g.Layout(reg, set())
    lines = [
        "// @generated by scripts/gen-vkdrv.py from vk.xml 1.4.335 and SPIRV-Headers " + SPIRV_TAG + ". Do not edit.",
        "//! Registry facts the interposer reads (scripts/gen-vkdrv.py).",
        "",
    ]
    for s in STYPES:
        if s not in reg.stype:
            die(f"{s} not in vk.xml")
        lines.append(f"pub const {s[len('VK_STRUCTURE_TYPE_'):]}: i32 = {reg.stype[s]};")
    lines.append("")
    for n, v in enum_values(xml, "VkDynamicState", DYNAMIC).items():
        lines.append(f"pub const {n[len('VK_'):]}: i32 = {v};")
    lines.append("")
    for t in SIZES:
        sa = lay.size_align(t)
        if isinstance(sa, str):
            die(f"{t}: {sa}")
        lines.append(f"pub const SIZE_{t}: usize = {sa[0]};")
    chain = {}
    for name, parents in reg.extends.items():
        if not any(p in CHAIN_PARENTS for p in parents):
            continue
        cat, ms = reg.types[name]
        if not ms or ms[0].name != "sType":
            continue
        values = (ms[0].values or "").split(",")
        sa = lay.size_align(name)
        if isinstance(sa, str):
            die(f"{name}: {sa}")
        for v in values:
            if v in reg.stype:
                chain[reg.stype[v]] = (sa[0], name)
    lines += ["", "/// (sType, size) of every struct that extends VkDeviceCreateInfo or",
              "/// VkPipelineRasterizationStateCreateInfo, sorted by sType.",
              "pub const CHAIN_SIZES: &[(i32, usize)] = &["]
    for st in sorted(chain):
        lines.append(f"    ({st}, {chain[st][0]}), // {chain[st][1]}")
    lines.append("];")
    gr = grammar()
    ops = {}
    for ins in gr["instructions"]:
        kinds = [o["kind"] for o in ins.get("operands", [])]
        name = ins["opname"]
        flags = 0
        if "IdResultType" in kinds:
            flags |= 1
        if "IdResult" in kinds:
            flags |= 2
        if name.startswith("OpAtomic"):
            flags |= 4
        if ins.get("class") in PURE_CLASSES or name in PURE_NAMES:
            flags |= 8
        if name in HARMLESS:
            flags |= 16
        ops[ins["opcode"]] = flags
    unknown = sorted((HARMLESS | PURE_NAMES) - {i["opname"] for i in gr["instructions"]})
    if unknown:
        die(f"named opcodes not in the grammar: {unknown}")
    lines += ["", "/// (opcode, flags) of every SPIR-V instruction, sorted by opcode: 1 has a result type, 2 has a",
              "/// result id, 4 atomic (reads and writes its pointer), 8 pure (result from operands only), 16 harmless\n"
              "/// without a result.",
              "pub const SPIRV_OPS: &[(u16, u8)] = &["]
    row = []
    for op in sorted(ops):
        row.append(f"({op}, {ops[op]})")
        if len(row) == 8:
            lines.append("    " + ", ".join(row) + ",")
            row = []
    if row:
        lines.append("    " + ", ".join(row) + ",")
    lines.append("];")
    return "\n".join(lines) + "\n"


def main():
    text = generate()
    if sys.argv[1:] == ["--check"]:
        cur = open(OUT).read() if os.path.isfile(OUT) else ""
        if cur != text:
            die(f"{os.path.relpath(OUT, ROOT)} is stale: run scripts/gen-vkdrv.py")
        print("gen-vkdrv: up to date")
        return
    if sys.argv[1:]:
        die("usage: gen-vkdrv.py [--check]")
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    open(OUT, "w").write(text)
    print(f"gen-vkdrv: wrote {os.path.relpath(OUT, ROOT)}")


if __name__ == "__main__":
    main()
