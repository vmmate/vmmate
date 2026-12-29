source_filename = "vmmate_air_golden.metal"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx14.0.0"

define void @air_golden_fill(i32 addrspace(1)* %out, <3 x i32> %gid) {
entry:
  %0 = extractelement <3 x i32> %gid, i32 0
  %1 = mul nuw nsw i32 %0, 3
  %2 = add nuw nsw i32 %1, 7
  %3 = zext i32 %0 to i64
  %4 = getelementptr inbounds i32, i32 addrspace(1)* %out, i64 %3
  store i32 %2, i32 addrspace(1)* %4, align 4
  ret void
}

!llvm.module.flags = !{!0, !1, !2, !3, !4, !5, !6, !7, !8}
!air.version = !{!9}
!air.language_version = !{!10}
!air.kernel = !{!15}

!0 = !{i32 2, !"SDK Version", [2 x i32] [i32 15, i32 0]}
!1 = !{i32 1, !"wchar_size", i32 4}
!2 = !{i32 7, !"frame-pointer", i32 2}
!3 = !{i32 7, !"air.max_device_buffers", i32 31}
!4 = !{i32 7, !"air.max_constant_buffers", i32 31}
!5 = !{i32 7, !"air.max_threadgroup_buffers", i32 31}
!6 = !{i32 7, !"air.max_textures", i32 128}
!7 = !{i32 7, !"air.max_read_write_textures", i32 8}
!8 = !{i32 7, !"air.max_samplers", i32 16}
!9 = !{i32 2, i32 6, i32 0}
!10 = !{!"Metal", i32 3, i32 1, i32 0}
!11 = !{}
!12 = !{i32 0, !"air.buffer", !"air.location_index", i32 0, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint", !"air.arg_name", !"out"}
!13 = !{i32 1, !"air.thread_position_in_grid", !"air.arg_type_name", !"uint3", !"air.arg_name", !"mtl_thread_position_in_grid"}
!14 = !{!12, !13}
!15 = !{void (i32 addrspace(1)*, <3 x i32>)* @air_golden_fill, !11, !14}
