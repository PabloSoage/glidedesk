// What the C++ side (OpenVR's classes) and the Rust side of the driver call in each other.
// Kept in step with src/ffi.rs.
#pragma once
#include <stdint.h>

extern "C" {

struct GdPose {
	float position[3];
	float rotation[4]; // w, x, y, z
	float velocity[3];
	float angular_velocity[3];
};

struct GdController {
	GdPose pose;
	uint32_t buttons;
	float trigger;
	float trackpad[2];
	float trackpad_force;
	float stick[2];
	float grip;
	float grip_force;
	float fingers[4];
	float battery;
};

struct GdBone {
	float position[3];
	float rotation[4]; // w, x, y, z
};

struct GdHeadset {
	char manufacturer[64];
	char model[64];
	float refresh;
	uint32_t render[2];
	float ipd;
	float projection[2][4]; // left, right, top, bottom
	float to_head[2][12];
	const float *hidden[2]; // pairs of floats
	uint32_t hidden_vertices[2];
	float play_area[2];
	uint64_t adapter_luid;
};

struct GdLayer {
	uint64_t texture[2];
	float bounds[2][4]; // u min, v min, u max, v max
	float pose[12];
	float prediction; // seconds from now
};

// Rust, called by the driver classes.
void gd_init();
void gd_shutdown();
void gd_headset(GdHeadset *out);
void gd_activated();
bool gd_create_textures(uint32_t pid, uint32_t w, uint32_t h, uint32_t format, uint32_t samples, uint64_t out[3]);
void gd_destroy_textures(uint64_t handle);
void gd_destroy_process_textures(uint32_t pid);
void gd_next_index(const uint64_t handles[2], uint32_t out[2]);
void gd_submit_layer(const GdLayer *layer);
void gd_present(uint64_t sync);
void gd_wait_vsync();
void gd_haptic(uint8_t hand, float seconds, float hz, float amplitude);

// C++, called by Rust. All of them do nothing outside SteamVR.
void gdx_log(const char *text);
void gdx_vsync();
void gdx_head(const GdPose *pose, bool worn);
void gdx_controller(uint8_t hand, const GdController *state); // null: not tracked
void gdx_skeleton(uint8_t hand, const GdBone *bones, uint32_t count);
void gdx_tracker(uint8_t id, const GdPose *pose); // null: not tracked
void gdx_headset_changed();
}
