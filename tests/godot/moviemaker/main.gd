extends Node3D
## Movie Maker subject: a fixed camera over lit, shadowed, textured and moving
## meshes under a procedural sky, built in code, with no input, audio, randomness or wall-clock time. Every motion is a
## function of the frame number; the scene holds still for the first WARMUP frames (Godot compiles pipelines in the
## background and draws with its ubershader until each is ready, so early frames may depend on timing: judges compare
## from frame WARMUP on). The run is meant for Godot's Movie Maker:
##   moviemaker.exe --write-movie C:\mm\out\f.png --fixed-fps 30 --quit-after <frames> [--rendering-driver d3d12]
## writes f00000000.png, f00000001.png, ... one per frame, stepping time by 1/30 s whatever the real frame time is, so
## frame N is the same image in every run on every machine with the same renderer.
## It covers Forward+ on the D3D12 rendering device: a directional light and an omni light with shadow maps, PBR
## materials (a mipmapped checker albedo, metallic, emissive into glow, an alpha-blended material), a procedural sky with
## its radiance cubemap (sky-lit ambient and reflections) and filmic tonemapping. README.md says what a PASS covers.
## Output: "MOVIEMAKER START driver=<driver> method=<method> adapter=<name> version=<godot>" at start (the driver that
## really runs: fallback to Vulkan is off in project.godot, so a failing D3D12 device ends the run instead of switching),
## "MOVIEMAKER warmup <WARMUP>", "MOVIEMAKER frame <n>" every 30 frames and "MOVIEMAKER END frames=<n>" when the tree exits.
## Build: tests/godot/moviemaker/build.sh <outdir> (Godot 4.7.2-stable editor and Windows export templates).

const WARMUP := 60

var frame := 0
var spinners: Array[MeshInstance3D] = []
var lamp: OmniLight3D


func _ready() -> void:
	print("MOVIEMAKER START driver=%s method=%s adapter=%s version=%s" % [
		RenderingServer.get_current_rendering_driver_name(), RenderingServer.get_current_rendering_method(),
		RenderingServer.get_video_adapter_name(), Engine.get_version_info().string])
	print("MOVIEMAKER warmup %d" % WARMUP)
	var sky_mat := ProceduralSkyMaterial.new()
	sky_mat.sky_top_color = Color(0.2, 0.35, 0.65)
	sky_mat.sky_horizon_color = Color(0.65, 0.7, 0.75)
	sky_mat.ground_bottom_color = Color(0.1, 0.09, 0.08)
	sky_mat.ground_horizon_color = Color(0.45, 0.42, 0.4)
	var sky := Sky.new()
	sky.sky_material = sky_mat
	sky.process_mode = Sky.PROCESS_MODE_QUALITY
	var env := Environment.new()
	env.background_mode = Environment.BG_SKY
	env.sky = sky
	env.ambient_light_source = Environment.AMBIENT_SOURCE_SKY
	env.reflected_light_source = Environment.REFLECTION_SOURCE_SKY
	env.tonemap_mode = Environment.TONE_MAPPER_FILMIC
	env.glow_enabled = true
	var world := WorldEnvironment.new()
	world.environment = env
	add_child(world)

	var cam := Camera3D.new()
	add_child(cam)
	cam.position = Vector3(0, 3.5, 8)
	cam.look_at(Vector3(0, 0.5, 0))

	var sun := DirectionalLight3D.new()
	sun.rotation_degrees = Vector3(-50, 30, 0)
	sun.shadow_enabled = true
	add_child(sun)
	lamp = OmniLight3D.new()
	lamp.light_color = Color(1, 0.6, 0.3)
	lamp.omni_range = 6.0
	lamp.shadow_enabled = true
	add_child(lamp)

	var floor_mat := StandardMaterial3D.new()
	floor_mat.albedo_texture = checker()
	floor_mat.uv1_scale = Vector3(4, 4, 1)
	var ground := PlaneMesh.new()
	ground.size = Vector2(12, 12)
	ground.material = floor_mat
	add_mesh(ground, Vector3.ZERO)

	var metal := StandardMaterial3D.new()
	metal.albedo_color = Color(0.8, 0.8, 0.85)
	metal.metallic = 1.0
	metal.roughness = 0.25
	var glow := StandardMaterial3D.new()
	glow.albedo_color = Color(0.2, 0.9, 0.4)
	glow.emission_enabled = true
	glow.emission = Color(0.2, 1.0, 0.4)
	glow.emission_energy_multiplier = 3.0
	var glass := StandardMaterial3D.new()
	glass.albedo_color = Color(0.3, 0.5, 1.0, 0.45)
	glass.transparency = BaseMaterial3D.TRANSPARENCY_ALPHA
	var paint := StandardMaterial3D.new()
	paint.albedo_color = Color(0.9, 0.25, 0.2)
	paint.roughness = 0.6

	var box := BoxMesh.new()
	box.material = paint
	var ball := SphereMesh.new()
	ball.material = metal
	var ring := TorusMesh.new()
	ring.material = glow
	var tube := CylinderMesh.new()
	tube.material = glass
	spinners.append(add_mesh(box, Vector3(-2.5, 0.75, 0)))
	spinners.append(add_mesh(ball, Vector3(-0.8, 0.75, 1)))
	spinners.append(add_mesh(ring, Vector3(0.9, 0.9, 0)))
	spinners.append(add_mesh(tube, Vector3(2.5, 1.0, 0.5)))


func checker() -> ImageTexture:
	var img := Image.create(64, 64, false, Image.FORMAT_RGBA8)
	for y in 64:
		for x in 64:
			var on := ((x >> 3) + (y >> 3)) & 1
			img.set_pixel(x, y, Color(0.85, 0.85, 0.8) if on else Color(0.25, 0.3, 0.35))
	img.generate_mipmaps()
	return ImageTexture.create_from_image(img)


func add_mesh(mesh: Mesh, at: Vector3) -> MeshInstance3D:
	var m := MeshInstance3D.new()
	m.mesh = mesh
	m.position = at
	add_child(m)
	return m


func _process(_delta: float) -> void:
	var t := maxi(frame - WARMUP, 0)
	for i in spinners.size():
		spinners[i].rotation = Vector3(0.013 * t * (i + 1), 0.021 * t, 0.007 * t * i)
	var a := 0.035 * t
	lamp.position = Vector3(3.0 * cos(a), 2.0, 3.0 * sin(a))
	if frame % 30 == 0:
		print("MOVIEMAKER frame %d" % frame)
	frame += 1


func _exit_tree() -> void:
	print("MOVIEMAKER END frames=%d" % frame)
