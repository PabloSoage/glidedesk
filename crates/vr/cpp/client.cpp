// OpenVR on the computer with the headset, as plain functions for src/steamvr.rs. SteamVR's
// own client library (vrclient_x64.dll) is loaded from where SteamVR is installed, so no
// openvr_api.dll has to be shipped.

// Our own version of what openvr_api.dll would do: no imports from it.
#define VR_API_PUBLIC 1
#include "openvr.h"
#include "ivrclientcore.h"

#include <windows.h>
#include <cstdio>
#include <cstring>

using namespace vr;

extern "C" {

struct GdcPose {
	float matrix[12];
	float velocity[3];
	float angular_velocity[3];
	uint32_t valid;
};

struct GdcHeadset {
	char manufacturer[64];
	char model[64];
	float refresh;
	uint32_t render[2];
	float ipd;
	float projection[2][4];
	float to_head[2][12];
	float play_area[2];
	int32_t adapter;
	uint32_t hidden_triangles[2];
};

struct GdcHand {
	GdcPose pose;
	uint32_t buttons;
	float trigger, trackpad[2], trackpad_force, stick[2], grip, grip_force;
	float fingers[4];
	float battery;
};

struct GdcTracking {
	GdcPose head;
	uint32_t worn;
	GdcHand hands[2];
	GdcPose trackers[8];
};
}

namespace {

HMODULE g_library;
IVRClientCore *g_core;
IVRSystem *g_system;
IVRCompositor *g_compositor;
IVRInput *g_input;
IVRChaperone *g_chaperone;
char g_error[512];

const char *const BOOLS[] = {"system", "a", "a_touch", "b", "b_touch", "trigger_click", "trigger_touch",
	"trackpad_touch", "stick_click", "stick_touch", "grip_touch"};
const int BOOL_COUNT = sizeof(BOOLS) / sizeof(BOOLS[0]);
enum Analog { TRIGGER, TRACKPAD, TRACKPAD_FORCE, STICK, GRIP, GRIP_FORCE, ANALOGS };
const char *const ANALOG[ANALOGS] = {"trigger", "trackpad", "trackpad_force", "stick", "grip", "grip_force"};

VRActionSetHandle_t g_set;
VRActionHandle_t g_bools[2][BOOL_COUNT], g_analogs[2][ANALOGS], g_skeleton[2], g_haptic[2];
// Which device is which tracker, by the order they were first seen.
TrackedDeviceIndex_t g_trackers[8];
int g_tracker_count;

template <typename T> bool get(T *&out, const char *version)
{
	EVRInitError e = VRInitError_None;
	out = static_cast<T *>(g_core->GetGenericInterface(version, &e));
	if (!out)
		snprintf(g_error, sizeof(g_error), "SteamVR has no %s: update SteamVR", version);
	return out != nullptr;
}

void copy(GdcPose *out, const TrackedDevicePose_t &p)
{
	memcpy(out->matrix, p.mDeviceToAbsoluteTracking.m, sizeof(out->matrix));
	memcpy(out->velocity, p.vVelocity.v, sizeof(out->velocity));
	memcpy(out->angular_velocity, p.vAngularVelocity.v, sizeof(out->angular_velocity));
	out->valid = p.bPoseIsValid && p.bDeviceIsConnected;
}

void string_property(ETrackedDeviceProperty prop, char out[64])
{
	out[0] = 0;
	g_system->GetStringTrackedDeviceProperty(k_unTrackedDeviceIndex_Hmd, prop, out, 64, nullptr);
}

} // namespace

extern "C" {

// Null when it worked, else what went wrong.
const char *gdc_init(const wchar_t *vrclient)
{
	g_library = LoadLibraryExW(vrclient, nullptr, LOAD_WITH_ALTERED_SEARCH_PATH);
	if (!g_library)
		return "SteamVR's client library (vrclient_x64.dll) did not load";
	typedef void *(*Factory)(const char *, int *);
	auto factory = reinterpret_cast<Factory>(GetProcAddress(g_library, "VRClientCoreFactory"));
	int code = 0;
	g_core = factory ? static_cast<IVRClientCore *>(factory(IVRClientCore_Version, &code)) : nullptr;
	if (!g_core)
		return "SteamVR's client library has another version: update SteamVR";
	EVRInitError e = g_core->Init(VRApplication_Scene, "");
	if (e != VRInitError_None) {
		snprintf(g_error, sizeof(g_error), "%s (%d)", g_core->GetEnglishStringForHmdError(e), (int)e);
		return g_error;
	}
	if (!get(g_system, IVRSystem_Version) || !get(g_compositor, IVRCompositor_Version)
		|| !get(g_input, IVRInput_Version) || !get(g_chaperone, IVRChaperone_Version))
		return g_error;
	g_compositor->SetTrackingSpace(TrackingUniverseStanding);
	return nullptr;
}

void gdc_shutdown()
{
	if (g_core)
		g_core->Cleanup();
	g_core = nullptr;
}

const char *gdc_actions(const char *manifest)
{
	auto e = g_input->SetActionManifestPath(manifest);
	if (e != VRInputError_None) {
		snprintf(g_error, sizeof(g_error), "SteamVR did not take the controller bindings (%d)", (int)e);
		return g_error;
	}
	g_input->GetActionSetHandle("/actions/main", &g_set);
	char name[64];
	for (int h = 0; h < 2; h++) {
		const char *side = h ? "right" : "left";
		for (int i = 0; i < BOOL_COUNT; i++) {
			snprintf(name, sizeof(name), "/actions/main/in/%s_%s", side, BOOLS[i]);
			g_input->GetActionHandle(name, &g_bools[h][i]);
		}
		for (int i = 0; i < ANALOGS; i++) {
			snprintf(name, sizeof(name), "/actions/main/in/%s_%s", side, ANALOG[i]);
			g_input->GetActionHandle(name, &g_analogs[h][i]);
		}
		snprintf(name, sizeof(name), "/actions/main/in/%s_skeleton", side);
		g_input->GetActionHandle(name, &g_skeleton[h]);
		snprintf(name, sizeof(name), "/actions/main/out/%s_haptic", side);
		g_input->GetActionHandle(name, &g_haptic[h]);
	}
	return nullptr;
}

// `hidden`: room for `room` vertices (pairs of floats) per eye.
void gdc_headset(GdcHeadset *out, float *hidden[2], uint32_t room)
{
	memset(out, 0, sizeof(*out));
	string_property(Prop_ManufacturerName_String, out->manufacturer);
	string_property(Prop_ModelNumber_String, out->model);
	out->refresh = g_system->GetFloatTrackedDeviceProperty(k_unTrackedDeviceIndex_Hmd, Prop_DisplayFrequency_Float);
	out->ipd = g_system->GetFloatTrackedDeviceProperty(k_unTrackedDeviceIndex_Hmd, Prop_UserIpdMeters_Float);
	g_system->GetRecommendedRenderTargetSize(&out->render[0], &out->render[1]);
	for (int i = 0; i < 2; i++) {
		auto eye = (EVREye)i;
		float *p = out->projection[i];
		g_system->GetProjectionRaw(eye, &p[0], &p[1], &p[2], &p[3]);
		auto m = g_system->GetEyeToHeadTransform(eye);
		memcpy(out->to_head[i], m.m, sizeof(m.m));
		auto mesh = g_system->GetHiddenAreaMesh(eye);
		if (mesh.pVertexData && mesh.unTriangleCount * 3 <= room) {
			out->hidden_triangles[i] = mesh.unTriangleCount;
			memcpy(hidden[i], mesh.pVertexData, mesh.unTriangleCount * 3 * sizeof(HmdVector2_t));
		}
	}
	g_chaperone->GetPlayAreaSize(&out->play_area[0], &out->play_area[1]);
	g_system->GetDXGIOutputInfo(&out->adapter);
}

// Poses `head_ahead` and `hands_ahead` seconds from now, and the controllers' state.
void gdc_track(float head_ahead, float hands_ahead, GdcTracking *out)
{
	memset(out, 0, sizeof(*out));
	TrackedDevicePose_t poses[k_unMaxTrackedDeviceCount];
	g_system->GetDeviceToAbsoluteTrackingPose(TrackingUniverseStanding, head_ahead, poses, 1);
	copy(&out->head, poses[0]);
	out->worn = g_system->GetTrackedDeviceActivityLevel(k_unTrackedDeviceIndex_Hmd) == k_EDeviceActivityLevel_UserInteraction;

	g_system->GetDeviceToAbsoluteTrackingPose(TrackingUniverseStanding, hands_ahead, poses, k_unMaxTrackedDeviceCount);
	VRActiveActionSet_t set = {};
	set.ulActionSet = g_set;
	g_input->UpdateActionState(&set, sizeof(set), 1);
	for (int h = 0; h < 2; h++) {
		auto id = g_system->GetTrackedDeviceIndexForControllerRole(h ? TrackedControllerRole_RightHand : TrackedControllerRole_LeftHand);
		if (id >= k_unMaxTrackedDeviceCount)
			continue;
		GdcHand &hand = out->hands[h];
		copy(&hand.pose, poses[id]);
		hand.battery = g_system->GetFloatTrackedDeviceProperty(id, Prop_DeviceBatteryPercentage_Float);
		for (int i = 0; i < BOOL_COUNT; i++) {
			InputDigitalActionData_t d = {};
			g_input->GetDigitalActionData(g_bools[h][i], &d, sizeof(d), k_ulInvalidInputValueHandle);
			hand.buttons |= uint32_t(d.bActive && d.bState) << i;
		}
		InputAnalogActionData_t a[ANALOGS] = {};
		for (int i = 0; i < ANALOGS; i++)
			g_input->GetAnalogActionData(g_analogs[h][i], &a[i], sizeof(a[i]), k_ulInvalidInputValueHandle);
		hand.trigger = a[TRIGGER].x;
		hand.trackpad[0] = a[TRACKPAD].x;
		hand.trackpad[1] = a[TRACKPAD].y;
		hand.trackpad_force = a[TRACKPAD_FORCE].x;
		hand.stick[0] = a[STICK].x;
		hand.stick[1] = a[STICK].y;
		hand.grip = a[GRIP].x;
		hand.grip_force = a[GRIP_FORCE].x;
		VRSkeletalSummaryData_t s = {};
		if (g_input->GetSkeletalSummaryData(g_skeleton[h], VRSummaryType_FromDevice, &s) == VRInputError_None)
			memcpy(hand.fingers, &s.flFingerCurl[VRFinger_Index], sizeof(hand.fingers));
	}
	for (TrackedDeviceIndex_t id = 1; id < k_unMaxTrackedDeviceCount; id++) {
		if (!poses[id].bDeviceIsConnected || g_system->GetTrackedDeviceClass(id) != TrackedDeviceClass_GenericTracker)
			continue;
		int n = 0;
		while (n < g_tracker_count && g_trackers[n] != id)
			n++;
		if (n == g_tracker_count) {
			if (n == 8)
				continue;
			g_trackers[g_tracker_count++] = id;
		}
		copy(&out->trackers[n], poses[id]);
	}
}

// 31 bones of 7 floats (position, rotation w x y z).
bool gdc_skeleton(uint8_t hand, float *out)
{
	InputSkeletalActionData_t d = {};
	if (g_input->GetSkeletalActionData(g_skeleton[hand], &d, sizeof(d)) != VRInputError_None || !d.bActive)
		return false;
	VRBoneTransform_t b[31];
	if (g_input->GetSkeletalBoneData(g_skeleton[hand], VRSkeletalTransformSpace_Parent, VRSkeletalMotionRange_WithController, b, 31) != VRInputError_None)
		return false;
	for (int i = 0; i < 31; i++) {
		const float v[7] = {b[i].position.v[0], b[i].position.v[1], b[i].position.v[2],
			b[i].orientation.w, b[i].orientation.x, b[i].orientation.y, b[i].orientation.z};
		memcpy(out + i * 7, v, sizeof(v));
	}
	return true;
}

// Until the compositor wants the next frame. 0, or a compositor error.
int gdc_wait()
{
	TrackedDevicePose_t p[1];
	return g_compositor->WaitGetPoses(p, 1, nullptr, 0);
}

// Seconds until a frame submitted now is seen.
float gdc_photons()
{
	static float delay = g_system->GetFloatTrackedDeviceProperty(k_unTrackedDeviceIndex_Hmd, Prop_SecondsFromVsyncToPhotons_Float);
	return g_compositor->GetFrameTimeRemaining() + delay;
}

// Both eyes side by side in one texture, rendered with the head at `pose`. 0, or a
// compositor error.
int gdc_submit(void *texture, const float pose[12])
{
	VRTextureWithPose_t t;
	t.handle = texture;
	t.eType = TextureType_DirectX;
	t.eColorSpace = ColorSpace_Gamma;
	memcpy(t.mDeviceToAbsoluteTracking.m, pose, sizeof(t.mDeviceToAbsoluteTracking.m));
	int result = 0;
	for (int i = 0; i < 2; i++) {
		VRTextureBounds_t b = {i * 0.5f, 0, i * 0.5f + 0.5f, 1};
		int e = g_compositor->Submit((EVREye)i, &t, &b, Submit_TextureWithPose);
		if (e)
			result = e;
	}
	return result;
}

// SteamVR is closing, or the user closed this application.
bool gdc_quit()
{
	VREvent_t e;
	bool quit = false;
	while (g_system->PollNextEvent(&e, sizeof(e)))
		if (e.eventType == VREvent_Quit) {
			g_system->AcknowledgeQuit_Exiting();
			quit = true;
		}
	return quit;
}

void gdc_haptic(uint8_t hand, float seconds, float hz, float amplitude)
{
	g_input->TriggerHapticVibrationAction(g_haptic[hand & 1], 0, seconds, hz, amplitude, k_ulInvalidInputValueHandle);
}
}
