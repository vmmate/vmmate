source_filename = "vmmate_air_golden.metal"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx14.0.0"

@air_golden_reduce.scratch = internal addrspace(3) global [64 x i32] undef, align 4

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

define void @air_golden_saxpy(float addrspace(1)* %0, float addrspace(1)* %1, float addrspace(2)* %2, <3 x i32> %3) {
entry:
  %4 = extractelement <3 x i32> %3, i32 0
  %5 = zext i32 %4 to i64
  %6 = getelementptr inbounds float, float addrspace(1)* %1, i64 %5
  %7 = getelementptr inbounds float, float addrspace(1)* %0, i64 %5
  %8 = load float, float addrspace(1)* %6, align 4
  %9 = load float, float addrspace(1)* %7, align 4
  %10 = load float, float addrspace(2)* %2, align 4
  %11 = fmul float %10, %8
  %12 = fadd float %11, %9
  store float %12, float addrspace(1)* %7, align 4
  ret void
}

define void @air_golden_reduce(i32 addrspace(1)* %0, i32 addrspace(1)* %1, <3 x i32> %2, <3 x i32> %3) "max-work-group-size"="64" {
entry:
  %4 = extractelement <3 x i32> %2, i32 0
  %5 = extractelement <3 x i32> %3, i32 0
  %6 = zext i32 %5 to i64
  %7 = zext i32 %4 to i64
  %8 = getelementptr inbounds i32, i32 addrspace(1)* %0, i64 %6
  %9 = load i32, i32 addrspace(1)* %8, align 4
  %10 = getelementptr inbounds [64 x i32], [64 x i32] addrspace(3)* @air_golden_reduce.scratch, i64 0, i64 %7
  store i32 %9, i32 addrspace(3)* %10, align 4
  call void @air.wg.barrier(i32 2, i32 1)
  br label %loop

loop:
  %11 = phi i32 [ 32, %entry ], [ %19, %cont ]
  %12 = icmp ult i32 %4, %11
  br i1 %12, label %add, label %cont

add:
  %13 = add nuw i32 %4, %11
  %14 = zext i32 %13 to i64
  %15 = getelementptr inbounds [64 x i32], [64 x i32] addrspace(3)* @air_golden_reduce.scratch, i64 0, i64 %14
  %16 = load i32, i32 addrspace(3)* %15, align 4
  %17 = load i32, i32 addrspace(3)* %10, align 4
  %18 = add i32 %16, %17
  store i32 %18, i32 addrspace(3)* %10, align 4
  br label %cont

cont:
  call void @air.wg.barrier(i32 2, i32 1)
  %19 = lshr i32 %11, 1
  %20 = icmp eq i32 %19, 0
  br i1 %20, label %tail, label %loop

tail:
  %21 = icmp eq i32 %4, 0
  br i1 %21, label %write, label %exit

write:
  %22 = getelementptr inbounds [64 x i32], [64 x i32] addrspace(3)* @air_golden_reduce.scratch, i64 0, i64 0
  %23 = load i32, i32 addrspace(3)* %22, align 4
  %24 = getelementptr inbounds i32, i32 addrspace(1)* %1, i64 0
  %25 = call i32 @air.atomic.global.add.u.i32(i32 addrspace(1)* %24, i32 %23, i32 0, i32 2, i1 true)
  br label %exit

exit:
  ret void
}

declare void @air.wg.barrier(i32, i32) nounwind convergent willreturn

declare i32 @air.atomic.global.add.u.i32(i32 addrspace(1)* nocapture, i32, i32, i32, i1) nounwind willreturn

!llvm.module.flags = !{!0, !1, !2, !3, !4, !5, !6, !7, !8}
!air.version = !{!9}
!air.language_version = !{!10}
!air.kernel = !{!15, !21, !27}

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
!16 = !{i32 0, !"air.buffer", !"air.location_index", i32 0, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"float", !"air.arg_name", !"y"}
!17 = !{i32 1, !"air.buffer", !"air.location_index", i32 1, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"float", !"air.arg_name", !"x"}
!18 = !{i32 2, !"air.buffer", !"air.location_index", i32 2, i32 1, !"air.read", !"air.address_space", i32 2, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"float", !"air.arg_name", !"a"}
!19 = !{i32 3, !"air.thread_position_in_grid", !"air.arg_type_name", !"uint3", !"air.arg_name", !"mtl_thread_position_in_grid"}
!20 = !{!16, !17, !18, !19}
!21 = !{void (float addrspace(1)*, float addrspace(1)*, float addrspace(2)*, <3 x i32>)* @air_golden_saxpy, !11, !20}
!22 = !{i32 0, !"air.buffer", !"air.location_index", i32 0, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint", !"air.arg_name", !"input"}
!23 = !{i32 1, !"air.buffer", !"air.location_index", i32 1, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint", !"air.arg_name", !"total"}
!24 = !{i32 2, !"air.thread_position_in_threadgroup", !"air.arg_type_name", !"uint3", !"air.arg_name", !"mtl_thread_position_in_threadgroup"}
!25 = !{!22, !23, !24, !19}
!26 = !{!"air.max_work_group_size", i32 64}
!27 = !{void (i32 addrspace(1)*, i32 addrspace(1)*, <3 x i32>, <3 x i32>)* @air_golden_reduce, !11, !25, !26}
