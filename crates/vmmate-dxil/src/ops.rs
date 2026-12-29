//! dx.op opcodes: every `call @dx.op.<name>.<overload>(i32 opcode, ...)` names its operation by
//! the first argument. Numbers and names from DirectXShaderCompiler (NCSA)
//! include/dxc/DXIL/DxilConstants.h `OpCode` (DXC v1.9.2609).

/// The number of call arguments (the opcode included) an opcode takes, if known.
pub fn arg_count(op: u32) -> Option<usize> {
    // hctdb.py defines these in loops: unary 6..=34, binary 35..=45, tertiary 48..=52
    match op {
        6..=34 => return Some(2),
        35..=45 => return Some(3),
        48..=52 => return Some(4),
        _ => {}
    }
    ARG_COUNTS
        .binary_search_by_key(&op, |x| x.0)
        .ok()
        .and_then(|i| ARG_COUNTS.get(i))
        .map(|x| x.1 as usize)
}

/// The name of an opcode, for diagnostics.
pub fn name(op: u32) -> &'static str {
    match NAMES.binary_search_by_key(&op, |x| x.0) {
        Ok(i) => NAMES.get(i).map_or("unknown", |x| x.1),
        Err(_) => "unknown",
    }
}

pub const TEMP_REG_LOAD: u32 = 0;
pub const TEMP_REG_STORE: u32 = 1;
pub const MIN_PREC_X_REG_LOAD: u32 = 2;
pub const MIN_PREC_X_REG_STORE: u32 = 3;
pub const LOAD_INPUT: u32 = 4;
pub const STORE_OUTPUT: u32 = 5;
pub const F_ABS: u32 = 6;
pub const SATURATE: u32 = 7;
pub const IS_NA_N: u32 = 8;
pub const IS_INF: u32 = 9;
pub const IS_FINITE: u32 = 10;
pub const IS_NORMAL: u32 = 11;
pub const COS: u32 = 12;
pub const SIN: u32 = 13;
pub const TAN: u32 = 14;
pub const ACOS: u32 = 15;
pub const ASIN: u32 = 16;
pub const ATAN: u32 = 17;
pub const HCOS: u32 = 18;
pub const HSIN: u32 = 19;
pub const HTAN: u32 = 20;
pub const EXP: u32 = 21;
pub const FRC: u32 = 22;
pub const LOG: u32 = 23;
pub const SQRT: u32 = 24;
pub const RSQRT: u32 = 25;
pub const ROUND_NE: u32 = 26;
pub const ROUND_NI: u32 = 27;
pub const ROUND_PI: u32 = 28;
pub const ROUND_Z: u32 = 29;
pub const BFREV: u32 = 30;
pub const COUNTBITS: u32 = 31;
pub const FIRSTBIT_LO: u32 = 32;
pub const FIRSTBIT_HI: u32 = 33;
pub const FIRSTBIT_S_HI: u32 = 34;
pub const F_MAX: u32 = 35;
pub const F_MIN: u32 = 36;
pub const I_MAX: u32 = 37;
pub const I_MIN: u32 = 38;
pub const U_MAX: u32 = 39;
pub const U_MIN: u32 = 40;
pub const I_MUL: u32 = 41;
pub const U_MUL: u32 = 42;
pub const U_DIV: u32 = 43;
pub const U_ADDC: u32 = 44;
pub const U_SUBB: u32 = 45;
pub const F_MAD: u32 = 46;
pub const FMA: u32 = 47;
pub const I_MAD: u32 = 48;
pub const U_MAD: u32 = 49;
pub const MSAD: u32 = 50;
pub const IBFE: u32 = 51;
pub const UBFE: u32 = 52;
pub const BFI: u32 = 53;
pub const DOT2: u32 = 54;
pub const DOT3: u32 = 55;
pub const DOT4: u32 = 56;
pub const CREATE_HANDLE: u32 = 57;
pub const C_BUFFER_LOAD: u32 = 58;
pub const C_BUFFER_LOAD_LEGACY: u32 = 59;
pub const SAMPLE: u32 = 60;
pub const SAMPLE_BIAS: u32 = 61;
pub const SAMPLE_LEVEL: u32 = 62;
pub const SAMPLE_GRAD: u32 = 63;
pub const SAMPLE_CMP: u32 = 64;
pub const SAMPLE_CMP_LEVEL_ZERO: u32 = 65;
pub const TEXTURE_LOAD: u32 = 66;
pub const TEXTURE_STORE: u32 = 67;
pub const BUFFER_LOAD: u32 = 68;
pub const BUFFER_STORE: u32 = 69;
pub const BUFFER_UPDATE_COUNTER: u32 = 70;
pub const CHECK_ACCESS_FULLY_MAPPED: u32 = 71;
pub const GET_DIMENSIONS: u32 = 72;
pub const TEXTURE_GATHER: u32 = 73;
pub const TEXTURE_GATHER_CMP: u32 = 74;
pub const TEXTURE2_DMS_GET_SAMPLE_POSITION: u32 = 75;
pub const RENDER_TARGET_GET_SAMPLE_POSITION: u32 = 76;
pub const RENDER_TARGET_GET_SAMPLE_COUNT: u32 = 77;
pub const ATOMIC_BIN_OP: u32 = 78;
pub const ATOMIC_COMPARE_EXCHANGE: u32 = 79;
pub const BARRIER: u32 = 80;
pub const CALCULATE_LOD: u32 = 81;
pub const DISCARD: u32 = 82;
pub const DERIV_COARSE_X: u32 = 83;
pub const DERIV_COARSE_Y: u32 = 84;
pub const DERIV_FINE_X: u32 = 85;
pub const DERIV_FINE_Y: u32 = 86;
pub const EVAL_SNAPPED: u32 = 87;
pub const EVAL_SAMPLE_INDEX: u32 = 88;
pub const EVAL_CENTROID: u32 = 89;
pub const SAMPLE_INDEX: u32 = 90;
pub const COVERAGE: u32 = 91;
pub const INNER_COVERAGE: u32 = 92;
pub const THREAD_ID: u32 = 93;
pub const GROUP_ID: u32 = 94;
pub const THREAD_ID_IN_GROUP: u32 = 95;
pub const FLATTENED_THREAD_ID_IN_GROUP: u32 = 96;
pub const EMIT_STREAM: u32 = 97;
pub const CUT_STREAM: u32 = 98;
pub const EMIT_THEN_CUT_STREAM: u32 = 99;
pub const GS_INSTANCE_ID: u32 = 100;
pub const MAKE_DOUBLE: u32 = 101;
pub const SPLIT_DOUBLE: u32 = 102;
pub const LOAD_OUTPUT_CONTROL_POINT: u32 = 103;
pub const LOAD_PATCH_CONSTANT: u32 = 104;
pub const DOMAIN_LOCATION: u32 = 105;
pub const STORE_PATCH_CONSTANT: u32 = 106;
pub const OUTPUT_CONTROL_POINT_ID: u32 = 107;
pub const PRIMITIVE_ID: u32 = 108;
pub const CYCLE_COUNTER_LEGACY: u32 = 109;
pub const WAVE_IS_FIRST_LANE: u32 = 110;
pub const WAVE_GET_LANE_INDEX: u32 = 111;
pub const WAVE_GET_LANE_COUNT: u32 = 112;
pub const WAVE_ANY_TRUE: u32 = 113;
pub const WAVE_ALL_TRUE: u32 = 114;
pub const WAVE_ACTIVE_ALL_EQUAL: u32 = 115;
pub const WAVE_ACTIVE_BALLOT: u32 = 116;
pub const WAVE_READ_LANE_AT: u32 = 117;
pub const WAVE_READ_LANE_FIRST: u32 = 118;
pub const WAVE_ACTIVE_OP: u32 = 119;
pub const WAVE_ACTIVE_BIT: u32 = 120;
pub const WAVE_PREFIX_OP: u32 = 121;
pub const QUAD_READ_LANE_AT: u32 = 122;
pub const QUAD_OP: u32 = 123;
pub const BITCAST_I16TO_F16: u32 = 124;
pub const BITCAST_F16TO_I16: u32 = 125;
pub const BITCAST_I32TO_F32: u32 = 126;
pub const BITCAST_F32TO_I32: u32 = 127;
pub const BITCAST_I64TO_F64: u32 = 128;
pub const BITCAST_F64TO_I64: u32 = 129;
pub const LEGACY_F32_TO_F16: u32 = 130;
pub const LEGACY_F16_TO_F32: u32 = 131;
pub const LEGACY_DOUBLE_TO_FLOAT: u32 = 132;
pub const LEGACY_DOUBLE_TO_S_INT32: u32 = 133;
pub const LEGACY_DOUBLE_TO_U_INT32: u32 = 134;
pub const WAVE_ALL_BIT_COUNT: u32 = 135;
pub const WAVE_PREFIX_BIT_COUNT: u32 = 136;
pub const ATTRIBUTE_AT_VERTEX: u32 = 137;
pub const VIEW_ID: u32 = 138;
pub const RAW_BUFFER_LOAD: u32 = 139;
pub const RAW_BUFFER_STORE: u32 = 140;
pub const INSTANCE_ID: u32 = 141;
pub const INSTANCE_INDEX: u32 = 142;
pub const HIT_KIND: u32 = 143;
pub const RAY_FLAGS: u32 = 144;
pub const DISPATCH_RAYS_INDEX: u32 = 145;
pub const DISPATCH_RAYS_DIMENSIONS: u32 = 146;
pub const WORLD_RAY_ORIGIN: u32 = 147;
pub const WORLD_RAY_DIRECTION: u32 = 148;
pub const OBJECT_RAY_ORIGIN: u32 = 149;
pub const OBJECT_RAY_DIRECTION: u32 = 150;
pub const OBJECT_TO_WORLD: u32 = 151;
pub const WORLD_TO_OBJECT: u32 = 152;
pub const RAY_T_MIN: u32 = 153;
pub const RAY_T_CURRENT: u32 = 154;
pub const IGNORE_HIT: u32 = 155;
pub const ACCEPT_HIT_AND_END_SEARCH: u32 = 156;
pub const TRACE_RAY: u32 = 157;
pub const REPORT_HIT: u32 = 158;
pub const CALL_SHADER: u32 = 159;
pub const CREATE_HANDLE_FOR_LIB: u32 = 160;
pub const PRIMITIVE_INDEX: u32 = 161;
pub const DOT2_ADD_HALF: u32 = 162;
pub const DOT4_ADD_I8_PACKED: u32 = 163;
pub const DOT4_ADD_U8_PACKED: u32 = 164;
pub const WAVE_MATCH: u32 = 165;
pub const WAVE_MULTI_PREFIX_OP: u32 = 166;
pub const WAVE_MULTI_PREFIX_BIT_COUNT: u32 = 167;
pub const SET_MESH_OUTPUT_COUNTS: u32 = 168;
pub const EMIT_INDICES: u32 = 169;
pub const GET_MESH_PAYLOAD: u32 = 170;
pub const STORE_VERTEX_OUTPUT: u32 = 171;
pub const STORE_PRIMITIVE_OUTPUT: u32 = 172;
pub const DISPATCH_MESH: u32 = 173;
pub const WRITE_SAMPLER_FEEDBACK: u32 = 174;
pub const WRITE_SAMPLER_FEEDBACK_BIAS: u32 = 175;
pub const WRITE_SAMPLER_FEEDBACK_LEVEL: u32 = 176;
pub const WRITE_SAMPLER_FEEDBACK_GRAD: u32 = 177;
pub const ALLOCATE_RAY_QUERY: u32 = 178;
pub const RAY_QUERY_TRACE_RAY_INLINE: u32 = 179;
pub const RAY_QUERY_PROCEED: u32 = 180;
pub const RAY_QUERY_ABORT: u32 = 181;
pub const RAY_QUERY_COMMIT_NON_OPAQUE_TRIANGLE_HIT: u32 = 182;
pub const RAY_QUERY_COMMIT_PROCEDURAL_PRIMITIVE_HIT: u32 = 183;
pub const RAY_QUERY_COMMITTED_STATUS: u32 = 184;
pub const RAY_QUERY_CANDIDATE_TYPE: u32 = 185;
pub const RAY_QUERY_CANDIDATE_OBJECT_TO_WORLD3X4: u32 = 186;
pub const RAY_QUERY_CANDIDATE_WORLD_TO_OBJECT3X4: u32 = 187;
pub const RAY_QUERY_COMMITTED_OBJECT_TO_WORLD3X4: u32 = 188;
pub const RAY_QUERY_COMMITTED_WORLD_TO_OBJECT3X4: u32 = 189;
pub const RAY_QUERY_CANDIDATE_PROCEDURAL_PRIMITIVE_NON_OPAQUE: u32 = 190;
pub const RAY_QUERY_CANDIDATE_TRIANGLE_FRONT_FACE: u32 = 191;
pub const RAY_QUERY_COMMITTED_TRIANGLE_FRONT_FACE: u32 = 192;
pub const RAY_QUERY_CANDIDATE_TRIANGLE_BARYCENTRICS: u32 = 193;
pub const RAY_QUERY_COMMITTED_TRIANGLE_BARYCENTRICS: u32 = 194;
pub const RAY_QUERY_RAY_FLAGS: u32 = 195;
pub const RAY_QUERY_WORLD_RAY_ORIGIN: u32 = 196;
pub const RAY_QUERY_WORLD_RAY_DIRECTION: u32 = 197;
pub const RAY_QUERY_RAY_T_MIN: u32 = 198;
pub const RAY_QUERY_CANDIDATE_TRIANGLE_RAY_T: u32 = 199;
pub const RAY_QUERY_COMMITTED_RAY_T: u32 = 200;
pub const RAY_QUERY_CANDIDATE_INSTANCE_INDEX: u32 = 201;
pub const RAY_QUERY_CANDIDATE_INSTANCE_ID: u32 = 202;
pub const RAY_QUERY_CANDIDATE_GEOMETRY_INDEX: u32 = 203;
pub const RAY_QUERY_CANDIDATE_PRIMITIVE_INDEX: u32 = 204;
pub const RAY_QUERY_CANDIDATE_OBJECT_RAY_ORIGIN: u32 = 205;
pub const RAY_QUERY_CANDIDATE_OBJECT_RAY_DIRECTION: u32 = 206;
pub const RAY_QUERY_COMMITTED_INSTANCE_INDEX: u32 = 207;
pub const RAY_QUERY_COMMITTED_INSTANCE_ID: u32 = 208;
pub const RAY_QUERY_COMMITTED_GEOMETRY_INDEX: u32 = 209;
pub const RAY_QUERY_COMMITTED_PRIMITIVE_INDEX: u32 = 210;
pub const RAY_QUERY_COMMITTED_OBJECT_RAY_ORIGIN: u32 = 211;
pub const RAY_QUERY_COMMITTED_OBJECT_RAY_DIRECTION: u32 = 212;
pub const GEOMETRY_INDEX: u32 = 213;
pub const RAY_QUERY_CANDIDATE_INSTANCE_CONTRIBUTION_TO_HIT_GROUP_INDEX: u32 = 214;
pub const RAY_QUERY_COMMITTED_INSTANCE_CONTRIBUTION_TO_HIT_GROUP_INDEX: u32 = 215;
pub const ANNOTATE_HANDLE: u32 = 216;
pub const CREATE_HANDLE_FROM_BINDING: u32 = 217;
pub const CREATE_HANDLE_FROM_HEAP: u32 = 218;
pub const UNPACK4X8: u32 = 219;
pub const PACK4X8: u32 = 220;
pub const IS_HELPER_LANE: u32 = 221;
pub const QUAD_VOTE: u32 = 222;
pub const TEXTURE_GATHER_RAW: u32 = 223;
pub const SAMPLE_CMP_LEVEL: u32 = 224;
pub const TEXTURE_STORE_SAMPLE: u32 = 225;
pub const ALLOCATE_NODE_OUTPUT_RECORDS: u32 = 238;
pub const GET_NODE_RECORD_PTR: u32 = 239;
pub const INCREMENT_OUTPUT_COUNT: u32 = 240;
pub const OUTPUT_COMPLETE: u32 = 241;
pub const GET_INPUT_RECORD_COUNT: u32 = 242;
pub const FINISHED_CROSS_GROUP_SHARING: u32 = 243;
pub const BARRIER_BY_MEMORY_TYPE: u32 = 244;
pub const BARRIER_BY_MEMORY_HANDLE: u32 = 245;
pub const BARRIER_BY_NODE_RECORD_HANDLE: u32 = 246;
pub const CREATE_NODE_OUTPUT_HANDLE: u32 = 247;
pub const INDEX_NODE_HANDLE: u32 = 248;
pub const ANNOTATE_NODE_HANDLE: u32 = 249;
pub const CREATE_NODE_INPUT_RECORD_HANDLE: u32 = 250;
pub const ANNOTATE_NODE_RECORD_HANDLE: u32 = 251;
pub const NODE_OUTPUT_IS_VALID: u32 = 252;
pub const GET_REMAINING_RECURSION_LEVELS: u32 = 253;
pub const SAMPLE_CMP_GRAD: u32 = 254;
pub const SAMPLE_CMP_BIAS: u32 = 255;
pub const START_VERTEX_LOCATION: u32 = 256;
pub const START_INSTANCE_LOCATION: u32 = 257;
pub const ALLOCATE_RAY_QUERY2: u32 = 258;
pub const HIT_OBJECT_TRACE_RAY: u32 = 262;
pub const HIT_OBJECT_FROM_RAY_QUERY: u32 = 263;
pub const HIT_OBJECT_FROM_RAY_QUERY_WITH_ATTRS: u32 = 264;
pub const HIT_OBJECT_MAKE_MISS: u32 = 265;
pub const HIT_OBJECT_MAKE_NOP: u32 = 266;
pub const HIT_OBJECT_INVOKE: u32 = 267;
pub const MAYBE_REORDER_THREAD: u32 = 268;
pub const HIT_OBJECT_IS_MISS: u32 = 269;
pub const HIT_OBJECT_IS_HIT: u32 = 270;
pub const HIT_OBJECT_IS_NOP: u32 = 271;
pub const HIT_OBJECT_RAY_FLAGS: u32 = 272;
pub const HIT_OBJECT_RAY_T_MIN: u32 = 273;
pub const HIT_OBJECT_RAY_T_CURRENT: u32 = 274;
pub const HIT_OBJECT_WORLD_RAY_ORIGIN: u32 = 275;
pub const HIT_OBJECT_WORLD_RAY_DIRECTION: u32 = 276;
pub const HIT_OBJECT_OBJECT_RAY_ORIGIN: u32 = 277;
pub const HIT_OBJECT_OBJECT_RAY_DIRECTION: u32 = 278;
pub const HIT_OBJECT_OBJECT_TO_WORLD3X4: u32 = 279;
pub const HIT_OBJECT_WORLD_TO_OBJECT3X4: u32 = 280;
pub const HIT_OBJECT_GEOMETRY_INDEX: u32 = 281;
pub const HIT_OBJECT_INSTANCE_INDEX: u32 = 282;
pub const HIT_OBJECT_INSTANCE_ID: u32 = 283;
pub const HIT_OBJECT_PRIMITIVE_INDEX: u32 = 284;
pub const HIT_OBJECT_HIT_KIND: u32 = 285;
pub const HIT_OBJECT_SHADER_TABLE_INDEX: u32 = 286;
pub const HIT_OBJECT_SET_SHADER_TABLE_INDEX: u32 = 287;
pub const HIT_OBJECT_LOAD_LOCAL_ROOT_TABLE_CONSTANT: u32 = 288;
pub const HIT_OBJECT_ATTRIBUTES: u32 = 289;
pub const RAW_BUFFER_VECTOR_LOAD: u32 = 303;
pub const RAW_BUFFER_VECTOR_STORE: u32 = 304;
pub const VECTOR_REDUCE_AND: u32 = 309;
pub const VECTOR_REDUCE_OR: u32 = 310;
pub const F_DOT: u32 = 311;

/// Experimental DXIL ops (DXC `ExperimentalOps` table, opcodes from 0x8000_0000) that take a
/// resource handle (linear algebra on descriptors, SM 6.9+ previews).
pub const LINALG_MATRIX_LOAD_FROM_DESCRIPTOR: u32 = 0x8000_000E;
pub const LINALG_MATRIX_STORE_TO_DESCRIPTOR: u32 = 0x8000_0014;
pub const LINALG_MATRIX_ACCUMULATE_TO_DESCRIPTOR: u32 = 0x8000_001B;
pub const LINALG_VECTOR_ACCUMULATE_TO_DESCRIPTOR: u32 = 0x8000_001F;

/// dx.ops that take a resource handle (`%dx.types.Handle` argument) and never write memory
/// through it, sorted. Every other dx.op with a handle argument counts as writing through
/// each of its handles (`msl::res` heap write classification), so an opcode this table does
/// not know (a new shader model's, an experimental one) is classified as a write.
pub const HANDLE_READ_ONLY: &[u32] = &[
    C_BUFFER_LOAD,
    C_BUFFER_LOAD_LEGACY,
    SAMPLE,
    SAMPLE_BIAS,
    SAMPLE_LEVEL,
    SAMPLE_GRAD,
    SAMPLE_CMP,
    SAMPLE_CMP_LEVEL_ZERO,
    TEXTURE_LOAD,
    BUFFER_LOAD,
    GET_DIMENSIONS,
    TEXTURE_GATHER,
    TEXTURE_GATHER_CMP,
    75, // Texture2DMSGetSamplePosition
    CALCULATE_LOD,
    RAW_BUFFER_LOAD,
    157, // TraceRay (acceleration structure)
    179, // RayQuery_TraceRayInline (acceleration structure)
    ANNOTATE_HANDLE,
    223, // TextureGatherRaw
    224, // SampleCmpLevel
    245, // BarrierByMemoryHandle (orders, writes nothing itself)
    SAMPLE_CMP_GRAD,
    SAMPLE_CMP_BIAS,
    262, // HitObject_TraceRay (acceleration structure)
    RAW_BUFFER_VECTOR_LOAD,
    LINALG_MATRIX_LOAD_FROM_DESCRIPTOR,
];

/// Whether a dx.op may write memory through its handle arguments (not in `HANDLE_READ_ONLY`).
pub fn may_write_through_handles(op: u32) -> bool {
    HANDLE_READ_ONLY.binary_search(&op).is_err()
}

/// dx.op opcode names (DirectXShaderCompiler include/dxc/DXIL/DxilConstants.h, OpCode).
pub const NAMES: &[(u32, &str)] = &[
    (0, "TempRegLoad"),
    (1, "TempRegStore"),
    (2, "MinPrecXRegLoad"),
    (3, "MinPrecXRegStore"),
    (4, "LoadInput"),
    (5, "StoreOutput"),
    (6, "FAbs"),
    (7, "Saturate"),
    (8, "IsNaN"),
    (9, "IsInf"),
    (10, "IsFinite"),
    (11, "IsNormal"),
    (12, "Cos"),
    (13, "Sin"),
    (14, "Tan"),
    (15, "Acos"),
    (16, "Asin"),
    (17, "Atan"),
    (18, "Hcos"),
    (19, "Hsin"),
    (20, "Htan"),
    (21, "Exp"),
    (22, "Frc"),
    (23, "Log"),
    (24, "Sqrt"),
    (25, "Rsqrt"),
    (26, "Round_ne"),
    (27, "Round_ni"),
    (28, "Round_pi"),
    (29, "Round_z"),
    (30, "Bfrev"),
    (31, "Countbits"),
    (32, "FirstbitLo"),
    (33, "FirstbitHi"),
    (34, "FirstbitSHi"),
    (35, "FMax"),
    (36, "FMin"),
    (37, "IMax"),
    (38, "IMin"),
    (39, "UMax"),
    (40, "UMin"),
    (41, "IMul"),
    (42, "UMul"),
    (43, "UDiv"),
    (44, "UAddc"),
    (45, "USubb"),
    (46, "FMad"),
    (47, "Fma"),
    (48, "IMad"),
    (49, "UMad"),
    (50, "Msad"),
    (51, "Ibfe"),
    (52, "Ubfe"),
    (53, "Bfi"),
    (54, "Dot2"),
    (55, "Dot3"),
    (56, "Dot4"),
    (57, "CreateHandle"),
    (58, "CBufferLoad"),
    (59, "CBufferLoadLegacy"),
    (60, "Sample"),
    (61, "SampleBias"),
    (62, "SampleLevel"),
    (63, "SampleGrad"),
    (64, "SampleCmp"),
    (65, "SampleCmpLevelZero"),
    (66, "TextureLoad"),
    (67, "TextureStore"),
    (68, "BufferLoad"),
    (69, "BufferStore"),
    (70, "BufferUpdateCounter"),
    (71, "CheckAccessFullyMapped"),
    (72, "GetDimensions"),
    (73, "TextureGather"),
    (74, "TextureGatherCmp"),
    (75, "Texture2DMSGetSamplePosition"),
    (76, "RenderTargetGetSamplePosition"),
    (77, "RenderTargetGetSampleCount"),
    (78, "AtomicBinOp"),
    (79, "AtomicCompareExchange"),
    (80, "Barrier"),
    (81, "CalculateLOD"),
    (82, "Discard"),
    (83, "DerivCoarseX"),
    (84, "DerivCoarseY"),
    (85, "DerivFineX"),
    (86, "DerivFineY"),
    (87, "EvalSnapped"),
    (88, "EvalSampleIndex"),
    (89, "EvalCentroid"),
    (90, "SampleIndex"),
    (91, "Coverage"),
    (92, "InnerCoverage"),
    (93, "ThreadId"),
    (94, "GroupId"),
    (95, "ThreadIdInGroup"),
    (96, "FlattenedThreadIdInGroup"),
    (97, "EmitStream"),
    (98, "CutStream"),
    (99, "EmitThenCutStream"),
    (100, "GSInstanceID"),
    (101, "MakeDouble"),
    (102, "SplitDouble"),
    (103, "LoadOutputControlPoint"),
    (104, "LoadPatchConstant"),
    (105, "DomainLocation"),
    (106, "StorePatchConstant"),
    (107, "OutputControlPointID"),
    (108, "PrimitiveID"),
    (109, "CycleCounterLegacy"),
    (110, "WaveIsFirstLane"),
    (111, "WaveGetLaneIndex"),
    (112, "WaveGetLaneCount"),
    (113, "WaveAnyTrue"),
    (114, "WaveAllTrue"),
    (115, "WaveActiveAllEqual"),
    (116, "WaveActiveBallot"),
    (117, "WaveReadLaneAt"),
    (118, "WaveReadLaneFirst"),
    (119, "WaveActiveOp"),
    (120, "WaveActiveBit"),
    (121, "WavePrefixOp"),
    (122, "QuadReadLaneAt"),
    (123, "QuadOp"),
    (124, "BitcastI16toF16"),
    (125, "BitcastF16toI16"),
    (126, "BitcastI32toF32"),
    (127, "BitcastF32toI32"),
    (128, "BitcastI64toF64"),
    (129, "BitcastF64toI64"),
    (130, "LegacyF32ToF16"),
    (131, "LegacyF16ToF32"),
    (132, "LegacyDoubleToFloat"),
    (133, "LegacyDoubleToSInt32"),
    (134, "LegacyDoubleToUInt32"),
    (135, "WaveAllBitCount"),
    (136, "WavePrefixBitCount"),
    (137, "AttributeAtVertex"),
    (138, "ViewID"),
    (139, "RawBufferLoad"),
    (140, "RawBufferStore"),
    (141, "InstanceID"),
    (142, "InstanceIndex"),
    (143, "HitKind"),
    (144, "RayFlags"),
    (145, "DispatchRaysIndex"),
    (146, "DispatchRaysDimensions"),
    (147, "WorldRayOrigin"),
    (148, "WorldRayDirection"),
    (149, "ObjectRayOrigin"),
    (150, "ObjectRayDirection"),
    (151, "ObjectToWorld"),
    (152, "WorldToObject"),
    (153, "RayTMin"),
    (154, "RayTCurrent"),
    (155, "IgnoreHit"),
    (156, "AcceptHitAndEndSearch"),
    (157, "TraceRay"),
    (158, "ReportHit"),
    (159, "CallShader"),
    (160, "CreateHandleForLib"),
    (161, "PrimitiveIndex"),
    (162, "Dot2AddHalf"),
    (163, "Dot4AddI8Packed"),
    (164, "Dot4AddU8Packed"),
    (165, "WaveMatch"),
    (166, "WaveMultiPrefixOp"),
    (167, "WaveMultiPrefixBitCount"),
    (168, "SetMeshOutputCounts"),
    (169, "EmitIndices"),
    (170, "GetMeshPayload"),
    (171, "StoreVertexOutput"),
    (172, "StorePrimitiveOutput"),
    (173, "DispatchMesh"),
    (174, "WriteSamplerFeedback"),
    (175, "WriteSamplerFeedbackBias"),
    (176, "WriteSamplerFeedbackLevel"),
    (177, "WriteSamplerFeedbackGrad"),
    (178, "AllocateRayQuery"),
    (179, "RayQuery_TraceRayInline"),
    (180, "RayQuery_Proceed"),
    (181, "RayQuery_Abort"),
    (182, "RayQuery_CommitNonOpaqueTriangleHit"),
    (183, "RayQuery_CommitProceduralPrimitiveHit"),
    (184, "RayQuery_CommittedStatus"),
    (185, "RayQuery_CandidateType"),
    (186, "RayQuery_CandidateObjectToWorld3x4"),
    (187, "RayQuery_CandidateWorldToObject3x4"),
    (188, "RayQuery_CommittedObjectToWorld3x4"),
    (189, "RayQuery_CommittedWorldToObject3x4"),
    (190, "RayQuery_CandidateProceduralPrimitiveNonOpaque"),
    (191, "RayQuery_CandidateTriangleFrontFace"),
    (192, "RayQuery_CommittedTriangleFrontFace"),
    (193, "RayQuery_CandidateTriangleBarycentrics"),
    (194, "RayQuery_CommittedTriangleBarycentrics"),
    (195, "RayQuery_RayFlags"),
    (196, "RayQuery_WorldRayOrigin"),
    (197, "RayQuery_WorldRayDirection"),
    (198, "RayQuery_RayTMin"),
    (199, "RayQuery_CandidateTriangleRayT"),
    (200, "RayQuery_CommittedRayT"),
    (201, "RayQuery_CandidateInstanceIndex"),
    (202, "RayQuery_CandidateInstanceID"),
    (203, "RayQuery_CandidateGeometryIndex"),
    (204, "RayQuery_CandidatePrimitiveIndex"),
    (205, "RayQuery_CandidateObjectRayOrigin"),
    (206, "RayQuery_CandidateObjectRayDirection"),
    (207, "RayQuery_CommittedInstanceIndex"),
    (208, "RayQuery_CommittedInstanceID"),
    (209, "RayQuery_CommittedGeometryIndex"),
    (210, "RayQuery_CommittedPrimitiveIndex"),
    (211, "RayQuery_CommittedObjectRayOrigin"),
    (212, "RayQuery_CommittedObjectRayDirection"),
    (213, "GeometryIndex"),
    (214, "RayQuery_CandidateInstanceContributionToHitGroupIndex"),
    (215, "RayQuery_CommittedInstanceContributionToHitGroupIndex"),
    (216, "AnnotateHandle"),
    (217, "CreateHandleFromBinding"),
    (218, "CreateHandleFromHeap"),
    (219, "Unpack4x8"),
    (220, "Pack4x8"),
    (221, "IsHelperLane"),
    (222, "QuadVote"),
    (223, "TextureGatherRaw"),
    (224, "SampleCmpLevel"),
    (225, "TextureStoreSample"),
    (238, "AllocateNodeOutputRecords"),
    (239, "GetNodeRecordPtr"),
    (240, "IncrementOutputCount"),
    (241, "OutputComplete"),
    (242, "GetInputRecordCount"),
    (243, "FinishedCrossGroupSharing"),
    (244, "BarrierByMemoryType"),
    (245, "BarrierByMemoryHandle"),
    (246, "BarrierByNodeRecordHandle"),
    (247, "CreateNodeOutputHandle"),
    (248, "IndexNodeHandle"),
    (249, "AnnotateNodeHandle"),
    (250, "CreateNodeInputRecordHandle"),
    (251, "AnnotateNodeRecordHandle"),
    (252, "NodeOutputIsValid"),
    (253, "GetRemainingRecursionLevels"),
    (254, "SampleCmpGrad"),
    (255, "SampleCmpBias"),
    (256, "StartVertexLocation"),
    (257, "StartInstanceLocation"),
    (258, "AllocateRayQuery2"),
    (262, "HitObject_TraceRay"),
    (263, "HitObject_FromRayQuery"),
    (264, "HitObject_FromRayQueryWithAttrs"),
    (265, "HitObject_MakeMiss"),
    (266, "HitObject_MakeNop"),
    (267, "HitObject_Invoke"),
    (268, "MaybeReorderThread"),
    (269, "HitObject_IsMiss"),
    (270, "HitObject_IsHit"),
    (271, "HitObject_IsNop"),
    (272, "HitObject_RayFlags"),
    (273, "HitObject_RayTMin"),
    (274, "HitObject_RayTCurrent"),
    (275, "HitObject_WorldRayOrigin"),
    (276, "HitObject_WorldRayDirection"),
    (277, "HitObject_ObjectRayOrigin"),
    (278, "HitObject_ObjectRayDirection"),
    (279, "HitObject_ObjectToWorld3x4"),
    (280, "HitObject_WorldToObject3x4"),
    (281, "HitObject_GeometryIndex"),
    (282, "HitObject_InstanceIndex"),
    (283, "HitObject_InstanceID"),
    (284, "HitObject_PrimitiveIndex"),
    (285, "HitObject_HitKind"),
    (286, "HitObject_ShaderTableIndex"),
    (287, "HitObject_SetShaderTableIndex"),
    (288, "HitObject_LoadLocalRootTableConstant"),
    (289, "HitObject_Attributes"),
    (303, "RawBufferVectorLoad"),
    (304, "RawBufferVectorStore"),
    (309, "VectorReduceAnd"),
    (310, "VectorReduceOr"),
    (311, "FDot"),
];
/// Number of call arguments (the opcode included) of each dx.op, from DXC utils/hct/hctdb.py.
pub const ARG_COUNTS: &[(u32, u32)] = &[
    (0, 2),
    (1, 3),
    (2, 4),
    (3, 5),
    (4, 5),
    (5, 5),
    (46, 4),
    (47, 4),
    (53, 5),
    (54, 5),
    (55, 7),
    (56, 9),
    (57, 5),
    (58, 4),
    (59, 3),
    (60, 11),
    (61, 12),
    (62, 11),
    (63, 17),
    (64, 12),
    (65, 11),
    (66, 9),
    (67, 10),
    (68, 4),
    (69, 9),
    (70, 3),
    (71, 2),
    (72, 3),
    (73, 10),
    (74, 11),
    (75, 3),
    (76, 2),
    (77, 1),
    (78, 7),
    (79, 7),
    (80, 2),
    (81, 7),
    (82, 2),
    (83, 2),
    (84, 2),
    (85, 2),
    (86, 2),
    (87, 6),
    (88, 5),
    (89, 4),
    (90, 1),
    (91, 1),
    (92, 1),
    (93, 2),
    (94, 2),
    (95, 2),
    (96, 1),
    (97, 2),
    (98, 2),
    (99, 2),
    (100, 1),
    (101, 3),
    (102, 2),
    (103, 5),
    (104, 4),
    (105, 2),
    (106, 5),
    (107, 1),
    (108, 1),
    (109, 1),
    (110, 1),
    (111, 1),
    (112, 1),
    (113, 2),
    (114, 2),
    (115, 2),
    (116, 2),
    (117, 3),
    (118, 2),
    (119, 4),
    (120, 3),
    (121, 4),
    (122, 3),
    (123, 3),
    (124, 2),
    (125, 2),
    (126, 2),
    (127, 2),
    (128, 2),
    (129, 2),
    (130, 2),
    (131, 2),
    (132, 2),
    (133, 2),
    (134, 2),
    (135, 2),
    (136, 2),
    (137, 5),
    (138, 1),
    (139, 6),
    (140, 10),
    (141, 1),
    (142, 1),
    (143, 1),
    (144, 1),
    (145, 2),
    (146, 2),
    (147, 2),
    (148, 2),
    (149, 2),
    (150, 2),
    (151, 3),
    (152, 3),
    (153, 1),
    (154, 1),
    (155, 1),
    (156, 1),
    (157, 16),
    (158, 4),
    (159, 3),
    (160, 2),
    (161, 1),
    (162, 6),
    (163, 4),
    (164, 4),
    (165, 2),
    (166, 8),
    (167, 6),
    (168, 3),
    (169, 5),
    (170, 1),
    (171, 6),
    (172, 6),
    (173, 5),
    (174, 9),
    (175, 10),
    (176, 9),
    (177, 15),
    (178, 2),
    (179, 13),
    (180, 2),
    (181, 2),
    (182, 2),
    (183, 3),
    (184, 2),
    (185, 2),
    (186, 4),
    (187, 4),
    (188, 4),
    (189, 4),
    (190, 2),
    (191, 2),
    (192, 2),
    (193, 3),
    (194, 3),
    (195, 2),
    (196, 3),
    (197, 3),
    (198, 2),
    (199, 2),
    (200, 2),
    (201, 2),
    (202, 2),
    (203, 2),
    (204, 2),
    (205, 3),
    (206, 3),
    (207, 2),
    (208, 2),
    (209, 2),
    (210, 2),
    (211, 3),
    (212, 3),
    (213, 1),
    (214, 2),
    (215, 2),
    (216, 3),
    (217, 4),
    (218, 4),
    (219, 3),
    (220, 6),
    (221, 1),
    (222, 3),
    (223, 9),
    (224, 12),
    (225, 11),
    (238, 4),
    (239, 3),
    (240, 4),
    (241, 2),
    (242, 2),
    (243, 2),
    (244, 3),
    (245, 3),
    (246, 3),
    (247, 2),
    (248, 3),
    (249, 3),
    (250, 2),
    (251, 3),
    (252, 2),
    (253, 1),
    (254, 18),
    (255, 13),
    (256, 1),
    (257, 1),
    (258, 3),
    (262, 16),
    (263, 2),
    (264, 4),
    (265, 11),
    (266, 1),
    (267, 3),
    (268, 4),
    (269, 2),
    (270, 2),
    (271, 2),
    (272, 2),
    (273, 2),
    (274, 2),
    (275, 3),
    (276, 3),
    (277, 3),
    (278, 3),
    (279, 4),
    (280, 4),
    (281, 2),
    (282, 2),
    (283, 2),
    (284, 2),
    (285, 2),
    (286, 2),
    (287, 3),
    (288, 3),
    (289, 3),
    (303, 5),
    (304, 6),
    (309, 2),
    (310, 2),
    (311, 3),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Every dx.op with a resource handle argument in DXC (lib/DXIL/DxilOperations.cpp
    /// `GetOpFunc`: `A(pRes)` past the result, DXC main 2026-10 incl. the experimental
    /// table), as known writes or listed read-only. A new handle op must be added here and
    /// to one of the two lists; unlisted, it is classified as a write (the safe side).
    const RESOURCE_HANDLE_OPS: &[(u32, bool)] = &[
        // (opcode, writes)
        (C_BUFFER_LOAD, false),
        (C_BUFFER_LOAD_LEGACY, false),
        (SAMPLE, false),
        (SAMPLE_BIAS, false),
        (SAMPLE_LEVEL, false),
        (SAMPLE_GRAD, false),
        (SAMPLE_CMP, false),
        (SAMPLE_CMP_LEVEL_ZERO, false),
        (TEXTURE_LOAD, false),
        (TEXTURE_STORE, true),
        (BUFFER_LOAD, false),
        (BUFFER_STORE, true),
        (BUFFER_UPDATE_COUNTER, true),
        (GET_DIMENSIONS, false),
        (TEXTURE_GATHER, false),
        (TEXTURE_GATHER_CMP, false),
        (75, false),
        (ATOMIC_BIN_OP, true),
        (ATOMIC_COMPARE_EXCHANGE, true),
        (CALCULATE_LOD, false),
        (RAW_BUFFER_LOAD, false),
        (RAW_BUFFER_STORE, true),
        (157, false),
        (WRITE_SAMPLER_FEEDBACK, true),
        (WRITE_SAMPLER_FEEDBACK_BIAS, true),
        (WRITE_SAMPLER_FEEDBACK_LEVEL, true),
        (WRITE_SAMPLER_FEEDBACK_GRAD, true),
        (179, false),
        (ANNOTATE_HANDLE, false),
        (223, false),
        (224, false),
        (TEXTURE_STORE_SAMPLE, true),
        (245, false),
        (SAMPLE_CMP_GRAD, false),
        (SAMPLE_CMP_BIAS, false),
        (262, false),
        (RAW_BUFFER_VECTOR_LOAD, false),
        (RAW_BUFFER_VECTOR_STORE, true),
        // SM 6.9 cooperative vectors / linear algebra (experimental table in DXC main)
        (LINALG_MATRIX_LOAD_FROM_DESCRIPTOR, false),
        (LINALG_MATRIX_STORE_TO_DESCRIPTOR, true),
        (LINALG_MATRIX_ACCUMULATE_TO_DESCRIPTOR, true),
        (LINALG_VECTOR_ACCUMULATE_TO_DESCRIPTOR, true),
    ];

    #[test]
    fn handle_ops_are_classified_as_writes_or_read_only() {
        assert!(
            HANDLE_READ_ONLY.windows(2).all(|w| w[0] < w[1]),
            "sorted, no duplicates"
        );
        for &(op, writes) in RESOURCE_HANDLE_OPS {
            assert_eq!(
                may_write_through_handles(op),
                writes,
                "{op:#x} {}",
                name(op)
            );
        }
        // every read-only entry is a known handle op
        for op in HANDLE_READ_ONLY {
            assert!(
                RESOURCE_HANDLE_OPS.iter().any(|&(o, w)| o == *op && !w),
                "{op:#x} read-only but not a known handle op"
            );
        }
        // an opcode nobody listed (a future shader model's) writes
        assert!(may_write_through_handles(400));
        assert!(may_write_through_handles(0x8000_0019)); // LinAlgMatVecMul: unlisted, so a write
    }
}
