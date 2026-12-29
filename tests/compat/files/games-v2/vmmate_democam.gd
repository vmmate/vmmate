extends Node
## vmmate demo camera (games-v2 "motion first", docs/designs/gameplay-both-runtimes.md).
## Inert unless the game is started with the user argument --vmmate-democam (after "--").
## It moves the current 3D camera along a fixed wall-clock path, a slow yaw sweep around its
## start pose plus a dolly back and forth, so the measured segment renders changing views
## the same way on every runtime. The first key or mouse-button press hands the camera
## back to the demo, so scripted play takes over from there.

var active := false
var t := 0.0
var cam: Camera3D
var start: Transform3D


func _ready() -> void:
	active = OS.get_cmdline_user_args().has("--vmmate-democam")
	set_process(active)
	set_process_input(active)
	if active:
		print("vmmate democam: on")


func _input(event: InputEvent) -> void:
	if active and (event is InputEventKey or event is InputEventMouseButton) and event.is_pressed():
		active = false
		set_process(false)
		print("vmmate democam: off (input)")


func _process(delta: float) -> void:
	if cam == null or not is_instance_valid(cam):
		cam = get_viewport().get_camera_3d()
		if cam == null:
			return
		start = cam.global_transform
		t = 0.0
	t += delta
	var yaw := 0.6 * sin(t * TAU / 20.0)  # +-34 degrees, 20 s period
	var dolly := 2.0 * sin(t * TAU / 14.0)  # +-2 units along the start view direction
	var b := start.basis.rotated(Vector3.UP, yaw)
	cam.global_transform = Transform3D(b, start.origin - start.basis.z * dolly)
