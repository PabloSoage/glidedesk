// The SteamVR driver: a headset, two Index controllers and trackers whose state comes from
// the computer that has the real ones. Only OpenVR's classes are here; the video, the
// network and the timing are in Rust (bridge.h).

// glidedesk-vr links this and the client side of OpenVR (openvr.h) into one program; both
// headers define different things under the same names.
#define vr gd_vr_driver
#include "openvr_driver.h"

#include <atomic>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>
#include <vector>

#include "bridge.h"

using namespace vr;

namespace {

std::atomic<bool> g_running{false};

const uint64_t UNIVERSE = 0x676c696465; // any fixed number: "glide"

HmdMatrix34_t matrix(const float m[12])
{
	HmdMatrix34_t r;
	memcpy(r.m, m, sizeof(r.m));
	return r;
}

DriverPose_t make_pose(const GdPose *p, bool velocities)
{
	DriverPose_t d = {};
	d.qWorldFromDriverRotation.w = 1;
	d.qDriverFromHeadRotation.w = 1;
	d.qRotation.w = 1;
	d.deviceIsConnected = true;
	if (!p) {
		d.result = TrackingResult_Running_OutOfRange;
		return d;
	}
	d.poseIsValid = true;
	d.result = TrackingResult_Running_OK;
	d.qRotation = {p->rotation[0], p->rotation[1], p->rotation[2], p->rotation[3]};
	for (int i = 0; i < 3; i++) {
		d.vecPosition[i] = p->position[i];
		if (velocities) {
			d.vecVelocity[i] = p->velocity[i];
		}
	}
	if (velocities) {
		// Applications get angular velocities along the room's axes, but drivers give them
		// along the device's own: turned back by the inverse of the rotation.
		const auto &q = d.qRotation;
		const double x = -q.x, y = -q.y, z = -q.z;
		const float *v = p->angular_velocity;
		const double tx = 2 * (y * v[2] - z * v[1]), ty = 2 * (z * v[0] - x * v[2]), tz = 2 * (x * v[1] - y * v[0]);
		d.vecAngularVelocity[0] = v[0] + q.w * tx + (y * tz - z * ty);
		d.vecAngularVelocity[1] = v[1] + q.w * ty + (z * tx - x * tz);
		d.vecAngularVelocity[2] = v[2] + q.w * tz + (x * ty - y * tx);
	}
	return d;
}

void set_string(PropertyContainerHandle_t c, ETrackedDeviceProperty prop, const char *v)
{
	VRProperties()->SetStringProperty(c, prop, v);
}

class Device : public ITrackedDeviceServerDriver {
public:
	explicit Device(std::string serial) : serial_(std::move(serial)) {}
	const char *serial() const { return serial_.c_str(); }
	void Deactivate() override { id_ = k_unTrackedDeviceIndexInvalid; }
	void EnterStandby() override {}
	void *GetComponent(const char *) override { return nullptr; }
	void DebugRequest(const char *, char *out, uint32_t size) override
	{
		if (size)
			out[0] = 0;
	}
	DriverPose_t GetPose() override { return pose_; }

	void update(const GdPose *p, bool velocities)
	{
		if (id_ == k_unTrackedDeviceIndexInvalid)
			return;
		pose_ = make_pose(p, velocities);
		VRServerDriverHost()->TrackedDevicePoseUpdated(id_, pose_, sizeof(pose_));
	}

protected:
	EVRInitError activate(uint32_t id)
	{
		id_ = id;
		props_ = VRProperties()->TrackedDeviceToPropertyContainer(id);
		return VRInitError_None;
	}
	std::atomic<uint32_t> id_{k_unTrackedDeviceIndexInvalid};
	PropertyContainerHandle_t props_ = k_ulInvalidPropertyContainer;
	DriverPose_t pose_ = make_pose(nullptr, false);

private:
	std::string serial_;
};

class Head final : public Device, public IVRDisplayComponent, public IVRDriverDirectModeComponent {
public:
	Head() : Device("glidedesk-hmd") {}

	EVRInitError Activate(uint32_t id) override
	{
		activate(id);
		GdHeadset h = {};
		gd_headset(&h);
		auto *p = VRProperties();
		// What games look at to tell which headset this is.
		set_string(props_, Prop_ManufacturerName_String, h.manufacturer);
		set_string(props_, Prop_ModelNumber_String, h.model);
		set_string(props_, Prop_TrackingSystemName_String, "lighthouse");
		set_string(props_, Prop_RenderModelName_String, "generic_hmd");
		set_string(props_, Prop_NamedIconPathDeviceReady_String, "{indexhmd}/icons/headset_status_ready.png");
		set_string(props_, Prop_NamedIconPathDeviceOff_String, "{indexhmd}/icons/headset_status_off.png");
		set_string(props_, Prop_NamedIconPathDeviceSearching_String, "{indexhmd}/icons/headset_status_searching.gif");
		set_string(props_, Prop_NamedIconPathDeviceStandby_String, "{indexhmd}/icons/headset_status_standby.png");
		p->SetUint64Property(props_, Prop_CurrentUniverseId_Uint64, UNIVERSE);
		p->SetUint64Property(props_, Prop_GraphicsAdapterLuid_Uint64, h.adapter_luid);
		p->SetInt32Property(props_, Prop_HmdTrackingStyle_Int32, HmdTrackingStyle_Lighthouse);
		p->SetBoolProperty(props_, Prop_IsOnDesktop_Bool, false);
		p->SetBoolProperty(props_, Prop_DriverDirectModeSendsVsyncEvents_Bool, true);
		p->SetBoolProperty(props_, Prop_HasCamera_Bool, false);
		p->SetBoolProperty(props_, Prop_ContainsProximitySensor_Bool, true);
		// The headset's own computer draws the limits of its room.
		p->SetBoolProperty(props_, Prop_DriverProvidedChaperoneVisibility_Bool, false);
		// Reprojection happens on the headset's computer: here there are no photons.
		p->SetFloatProperty(props_, Prop_SecondsFromVsyncToPhotons_Float, 0.0f);
		p->SetFloatProperty(props_, Prop_UserHeadToEyeDepthMeters_Float, 0.0f);
		VRDriverInput()->CreateBooleanComponent(props_, "/proximity", &proximity_);
		apply(h);
		gd_activated();
		return VRInitError_None;
	}

	void *GetComponent(const char *name) override
	{
		if (!strcmp(name, IVRDisplayComponent_Version))
			return static_cast<IVRDisplayComponent *>(this);
		if (!strcmp(name, IVRDriverDirectModeComponent_Version))
			return static_cast<IVRDriverDirectModeComponent *>(this);
		return nullptr;
	}

	void headset_changed()
	{
		if (id_ == k_unTrackedDeviceIndexInvalid)
			return;
		GdHeadset h = {};
		gd_headset(&h);
		apply(h);
		auto *host = VRServerDriverHost();
		host->SetDisplayEyeToHead(id_, matrix(h.to_head[0]), matrix(h.to_head[1]));
		HmdRect2_t eye[2];
		for (int i = 0; i < 2; i++)
			eye[i] = {{h.projection[i][0], h.projection[i][2]}, {h.projection[i][1], h.projection[i][3]}};
		host->SetDisplayProjectionRaw(id_, eye[0], eye[1]);
		host->SetRecommendedRenderTargetSize(id_, h.render[0], h.render[1]);
	}

	void worn(bool on)
	{
		if (on != worn_.exchange(on) && proximity_)
			VRDriverInput()->UpdateBooleanComponent(proximity_, on, 0);
	}

	// IVRDisplayComponent. The driver takes the pictures before any distortion: the
	// headset's computer does it.
	void GetWindowBounds(int32_t *x, int32_t *y, uint32_t *w, uint32_t *h) override
	{
		*x = *y = 0;
		GetRecommendedRenderTargetSize(w, h);
		*w *= 2;
	}
	bool IsDisplayOnDesktop() override { return false; }
	bool IsDisplayRealDisplay() override { return false; }
	void GetRecommendedRenderTargetSize(uint32_t *w, uint32_t *h) override
	{
		GdHeadset s = {};
		gd_headset(&s);
		*w = s.render[0];
		*h = s.render[1];
	}
	void GetEyeOutputViewport(EVREye eye, uint32_t *x, uint32_t *y, uint32_t *w, uint32_t *h) override
	{
		GetRecommendedRenderTargetSize(w, h);
		*x = eye == Eye_Left ? 0 : *w;
		*y = 0;
	}
	void GetProjectionRaw(EVREye eye, float *l, float *r, float *t, float *b) override
	{
		GdHeadset s = {};
		gd_headset(&s);
		*l = s.projection[eye][0];
		*r = s.projection[eye][1];
		*t = s.projection[eye][2];
		*b = s.projection[eye][3];
	}
	DistortionCoordinates_t ComputeDistortion(EVREye, float u, float v) override
	{
		return {{u, v}, {u, v}, {u, v}};
	}
	bool ComputeInverseDistortion(HmdVector2_t *out, EVREye, uint32_t, float u, float v) override
	{
		*out = {u, v};
		return true;
	}

	// IVRDriverDirectModeComponent.
	void CreateSwapTextureSet(uint32_t pid, const SwapTextureSetDesc_t *d, SwapTextureSet_t *out) override
	{
		*out = {};
		uint64_t h[3] = {};
		if (gd_create_textures(pid, d->nWidth, d->nHeight, d->nFormat, d->nSampleCount, h))
			for (int i = 0; i < 3; i++)
				out->rSharedTextureHandles[i] = h[i];
	}
	void DestroySwapTextureSet(SharedTextureHandle_t h) override { gd_destroy_textures(h); }
	void DestroyAllSwapTextureSets(uint32_t pid) override { gd_destroy_process_textures(pid); }
	void GetNextSwapTextureSetIndex(SharedTextureHandle_t h[2], uint32_t (*out)[2]) override
	{
		uint64_t handles[2] = {h[0], h[1]};
		gd_next_index(handles, *out);
	}
	void SubmitLayer(const SubmitLayerPerEye_t (&eye)[2]) override
	{
		GdLayer l;
		for (int i = 0; i < 2; i++) {
			l.texture[i] = eye[i].hTexture;
			const auto &b = eye[i].bounds;
			l.bounds[i][0] = b.uMin;
			l.bounds[i][1] = b.vMin;
			l.bounds[i][2] = b.uMax;
			l.bounds[i][3] = b.vMax;
		}
		memcpy(l.pose, eye[0].mHmdPose.m, sizeof(l.pose));
		l.prediction = eye[0].flHmdPosePredictionTimeInSecondsFromNow;
		gd_submit_layer(&l);
	}
	void Present(SharedTextureHandle_t sync) override { gd_present(sync); }
	void PostPresent(const Throttling_t *) override { gd_wait_vsync(); }
	void GetFrameTiming(DriverDirectMode_FrameTiming *t) override
	{
		t->m_nNumFramePresents = 1;
		t->m_nNumMisPresented = 0;
		t->m_nNumDroppedFrames = 0;
		t->m_nReprojectionFlags = 0;
	}

private:
	// The properties that can change while SteamVR runs.
	void apply(const GdHeadset &h)
	{
		auto *p = VRProperties();
		p->SetFloatProperty(props_, Prop_DisplayFrequency_Float, h.refresh);
		p->SetFloatProperty(props_, Prop_UserIpdMeters_Float, h.ipd);
		for (int i = 0; i < 2; i++)
			VRHiddenArea()->SetHiddenArea((EVREye)i, k_eHiddenAreaMesh_Standard,
				(HmdVector2_t *)h.hidden[i], h.hidden_vertices[i]);
		// A room that is already set up: the floor is where the client says, and SteamVR
		// does not ask for a room setup here.
		float w = h.play_area[0] > 0.1f ? h.play_area[0] : 2.0f;
		float d = h.play_area[1] > 0.1f ? h.play_area[1] : 2.0f;
		float x = w / 2, z = d / 2;
		const float c[4][2] = {{-x, -z}, {-x, z}, {x, z}, {x, -z}};
		std::string walls;
		for (int i = 0; i < 4; i++) {
			const float *a = c[i], *b = c[(i + 1) % 4];
			char wall[256];
			snprintf(wall, sizeof(wall), "%s[[%.3f,0,%.3f],[%.3f,2.4,%.3f],[%.3f,2.4,%.3f],[%.3f,0,%.3f]]",
				i ? "," : "", a[0], a[1], a[0], a[1], b[0], b[1], b[0], b[1]);
			walls += wall;
		}
		char tail[512];
		snprintf(tail, sizeof(tail),
			"],\"play_area\":[%.3f,%.3f],"
			"\"seated\":{\"translation\":[0,1.2,0],\"yaw\":0},"
			"\"standing\":{\"translation\":[0,0,0],\"yaw\":0},"
			"\"time\":\"Tue Dec 22 12:00:00 2026\",\"universeID\":\"%llu\"}],\"version\":5}",
			w, d, (unsigned long long)UNIVERSE);
		std::string json = "{\"jsonid\":\"chaperone_info\",\"universes\":[{\"collision_bounds\":[" + walls + tail;
		set_string(props_, Prop_DriverProvidedChaperoneJson_String, json.c_str());
	}

	VRInputComponentHandle_t proximity_ = k_ulInvalidInputComponentHandle;
	std::atomic<bool> worn_{false};
};

// The components of an Index controller, in the order of GdController.
enum Bool { SYSTEM, A, A_TOUCH, B, B_TOUCH, TRIGGER, TRIGGER_TOUCH, PAD_TOUCH, STICK, STICK_TOUCH, GRIP_TOUCH, BOOLS };
const char *const BOOL_PATHS[BOOLS] = {
	"/input/system/click", "/input/a/click", "/input/a/touch", "/input/b/click", "/input/b/touch",
	"/input/trigger/click", "/input/trigger/touch", "/input/trackpad/touch",
	"/input/thumbstick/click", "/input/thumbstick/touch", "/input/grip/touch",
};
struct Scalar {
	const char *path;
	bool two_sided;
};
const Scalar SCALARS[] = {
	{"/input/trigger/value", false}, {"/input/trackpad/x", true}, {"/input/trackpad/y", true},
	{"/input/trackpad/force", false}, {"/input/thumbstick/x", true}, {"/input/thumbstick/y", true},
	{"/input/grip/value", false}, {"/input/grip/force", false},
	{"/input/finger/index", false}, {"/input/finger/middle", false},
	{"/input/finger/ring", false}, {"/input/finger/pinky", false},
};
const int SCALAR_COUNT = sizeof(SCALARS) / sizeof(SCALARS[0]);

class Hand final : public Device {
public:
	explicit Hand(uint8_t hand) : Device(hand ? "glidedesk-right" : "glidedesk-left"), hand_(hand) {}

	EVRInitError Activate(uint32_t id) override
	{
		std::lock_guard<std::mutex> lock(mutex_);
		activate(id);
		const char *side = hand_ ? "right" : "left";
		auto *p = VRProperties();
		set_string(props_, Prop_ManufacturerName_String, "Valve");
		set_string(props_, Prop_ModelNumber_String, hand_ ? "Knuckles Right" : "Knuckles Left");
		set_string(props_, Prop_TrackingSystemName_String, "lighthouse");
		set_string(props_, Prop_ControllerType_String, "knuckles");
		set_string(props_, Prop_InputProfilePath_String, "{indexcontroller}/input/index_controller_profile.json");
		set_string(props_, Prop_RenderModelName_String,
			hand_ ? "{indexcontroller}valve_controller_knu_1_0_right" : "{indexcontroller}valve_controller_knu_1_0_left");
		const std::string icon = std::string("{indexcontroller}/icons/") + side + "_controller_status_";
		set_string(props_, Prop_NamedIconPathDeviceReady_String, (icon + "ready.png").c_str());
		set_string(props_, Prop_NamedIconPathDeviceOff_String, (icon + "off.png").c_str());
		set_string(props_, Prop_NamedIconPathDeviceSearching_String, (icon + "searching.gif").c_str());
		p->SetInt32Property(props_, Prop_ControllerRoleHint_Int32,
			hand_ ? TrackedControllerRole_RightHand : TrackedControllerRole_LeftHand);
		p->SetBoolProperty(props_, Prop_DeviceProvidesBatteryStatus_Bool, true);

		auto *in = VRDriverInput();
		for (int i = 0; i < BOOLS; i++)
			in->CreateBooleanComponent(props_, BOOL_PATHS[i], &bools_[i]);
		for (int i = 0; i < SCALAR_COUNT; i++)
			in->CreateScalarComponent(props_, SCALARS[i].path, &scalars_[i], VRScalarType_Absolute,
				SCALARS[i].two_sided ? VRScalarUnits_NormalizedTwoSided : VRScalarUnits_NormalizedOneSided);
		in->CreateHapticComponent(props_, "/output/haptic", &haptic_);
		const std::string skeleton = std::string("/skeleton/hand/") + side;
		in->CreateSkeletonComponent(props_, (std::string("/input/skeleton/") + side).c_str(), skeleton.c_str(),
			"/pose/raw", VRSkeletalTracking_Partial, nullptr, 0, &skeleton_);
		return VRInitError_None;
	}

	void state(const GdController *c)
	{
		std::lock_guard<std::mutex> lock(mutex_);
		if (id_ == k_unTrackedDeviceIndexInvalid)
			return;
		static const GdController released = {};
		update(c ? &c->pose : nullptr, true);
		const GdController &s = c ? *c : released;
		auto *in = VRDriverInput();
		for (int i = 0; i < BOOLS; i++)
			if ((s.buttons ^ buttons_) >> i & 1)
				in->UpdateBooleanComponent(bools_[i], s.buttons >> i & 1, 0);
		buttons_ = s.buttons;
		const float v[SCALAR_COUNT] = {s.trigger, s.trackpad[0], s.trackpad[1], s.trackpad_force, s.stick[0], s.stick[1],
			s.grip, s.grip_force, s.fingers[0], s.fingers[1], s.fingers[2], s.fingers[3]};
		for (int i = 0; i < SCALAR_COUNT; i++)
			if (v[i] != values_[i])
				in->UpdateScalarComponent(scalars_[i], values_[i] = v[i], 0);
		if (c && (int)(c->battery * 100) != battery_) {
			battery_ = (int)(c->battery * 100);
			VRProperties()->SetFloatProperty(props_, Prop_DeviceBatteryPercentage_Float, c->battery);
		}
	}

	void skeleton(const GdBone *b, uint32_t n)
	{
		std::lock_guard<std::mutex> lock(mutex_);
		VRBoneTransform_t t[31];
		if (n != 31 || skeleton_ == k_ulInvalidInputComponentHandle)
			return;
		for (uint32_t i = 0; i < n; i++) {
			t[i].position = {{b[i].position[0], b[i].position[1], b[i].position[2], 1.0f}};
			t[i].orientation = {b[i].rotation[0], b[i].rotation[1], b[i].rotation[2], b[i].rotation[3]};
		}
		VRDriverInput()->UpdateSkeletonComponent(skeleton_, VRSkeletalMotionRange_WithController, t, n);
		VRDriverInput()->UpdateSkeletonComponent(skeleton_, VRSkeletalMotionRange_WithoutController, t, n);
	}

	bool is_haptic(VRInputComponentHandle_t h) const { return haptic_ != k_ulInvalidInputComponentHandle && h == haptic_; }

private:
	uint8_t hand_;
	std::mutex mutex_;
	VRInputComponentHandle_t bools_[BOOLS] = {}, scalars_[SCALAR_COUNT] = {};
	VRInputComponentHandle_t haptic_ = k_ulInvalidInputComponentHandle, skeleton_ = k_ulInvalidInputComponentHandle;
	uint32_t buttons_ = 0;
	float values_[SCALAR_COUNT] = {};
	int battery_ = -1;
};

class Tracker final : public Device {
public:
	explicit Tracker(uint8_t n) : Device("glidedesk-tracker-" + std::to_string(n)) {}
	EVRInitError Activate(uint32_t id) override
	{
		activate(id);
		set_string(props_, Prop_ManufacturerName_String, "HTC");
		set_string(props_, Prop_ModelNumber_String, "VIVE Tracker Pro MV");
		set_string(props_, Prop_TrackingSystemName_String, "lighthouse");
		set_string(props_, Prop_ControllerType_String, "vive_tracker");
		set_string(props_, Prop_InputProfilePath_String, "{htc}/input/vive_tracker_profile.json");
		set_string(props_, Prop_RenderModelName_String, "{htc}vr_tracker_vive_1_0");
		return VRInitError_None;
	}
};

const int TRACKERS = 8;
Head *g_head;
Hand *g_hands[2];
// Devices appear when they are first tracked, on whichever thread says so.
std::mutex g_devices;
bool g_hand_added[2];
Tracker *g_trackers[TRACKERS];

class Provider final : public IServerTrackedDeviceProvider {
public:
	EVRInitError Init(IVRDriverContext *context) override
	{
		VR_INIT_SERVER_DRIVER_CONTEXT(context);
		g_head = new Head();
		for (int i = 0; i < 2; i++)
			g_hands[i] = new Hand(i);
		g_running = true;
		gd_init();
		VRServerDriverHost()->TrackedDeviceAdded(g_head->serial(), TrackedDeviceClass_HMD, g_head);
		return VRInitError_None;
	}
	void Cleanup() override
	{
		g_running = false;
		gd_shutdown();
		VR_CLEANUP_SERVER_DRIVER_CONTEXT();
	}
	const char *const *GetInterfaceVersions() override { return k_InterfaceVersions; }
	void RunFrame() override
	{
		VREvent_t e;
		while (VRServerDriverHost()->PollNextEvent(&e, sizeof(e))) {
			if (e.eventType != VREvent_Input_HapticVibration)
				continue;
			const auto &h = e.data.hapticVibration;
			for (int i = 0; i < 2; i++)
				if (g_hands[i]->is_haptic(h.componentHandle))
					gd_haptic(i, h.fDurationSeconds, h.fFrequency, h.fAmplitude);
		}
	}
	bool ShouldBlockStandbyMode() override { return false; }
	void EnterStandby() override {}
	void LeaveStandby() override {}
};

Provider g_provider;

} // namespace

extern "C" {

// HmdDriverFactory (exported from Rust) ends here.
void *gdx_factory(const char *name, int *error)
{
	if (!strcmp(name, IServerTrackedDeviceProvider_Version))
		return &g_provider;
	if (error)
		*error = VRInitError_Init_InterfaceNotFound;
	return nullptr;
}

void gdx_log(const char *text)
{
	if (g_running && VRDriverLog())
		VRDriverLog()->Log(text);
}

void gdx_vsync()
{
	if (g_running)
		VRServerDriverHost()->VsyncEvent(0);
}

void gdx_head(const GdPose *pose, bool worn)
{
	if (!g_running)
		return;
	// Already predicted by the client to when the frame is seen: no velocities, so that
	// SteamVR renders with exactly this pose.
	g_head->update(pose, false);
	g_head->worn(worn);
}

void gdx_controller(uint8_t hand, const GdController *state)
{
	if (!g_running || hand > 1)
		return;
	if (state) {
		std::lock_guard<std::mutex> lock(g_devices);
		if (!g_hand_added[hand]) {
			g_hand_added[hand] = true;
			VRServerDriverHost()->TrackedDeviceAdded(g_hands[hand]->serial(), TrackedDeviceClass_Controller, g_hands[hand]);
		}
	}
	g_hands[hand]->state(state);
}

void gdx_skeleton(uint8_t hand, const GdBone *bones, uint32_t count)
{
	if (g_running && hand <= 1)
		g_hands[hand]->skeleton(bones, count);
}

void gdx_tracker(uint8_t id, const GdPose *pose)
{
	if (!g_running || id >= TRACKERS)
		return;
	std::lock_guard<std::mutex> lock(g_devices);
	if (!g_trackers[id]) {
		if (!pose)
			return;
		g_trackers[id] = new Tracker(id);
		VRServerDriverHost()->TrackedDeviceAdded(g_trackers[id]->serial(), TrackedDeviceClass_GenericTracker, g_trackers[id]);
	}
	g_trackers[id]->update(pose, true);
}

void gdx_headset_changed()
{
	if (g_running)
		g_head->headset_changed();
}
}
