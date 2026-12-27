// jamjar-vst3check — headless live gate for the VST3 bundle.
//
// Loads the freshly built JamJar.vst3 exactly like a host does (dlopen +
// GetPluginFactory), instantiates the processor, feeds transport snapshots
// and a signal at wall-clock pace, then measures the rendered output:
//   * "others": the hub's sim sine tones (440/330/220 Hz) must be audible
//   * "click": the 1500 Hz accent must cluster on bar lines
// Run it while jamjar-hub + jamjar-sim are live (tools/vst3_build.sh does).
//
// Only needs SDK headers — the Steinberg ABI is pure vtables.

#include "pluginterfaces/base/funknown.h"
#include "pluginterfaces/base/ipluginbase.h"
#include "pluginterfaces/vst/ivstaudioprocessor.h"
#include "pluginterfaces/vst/ivstcomponent.h"
#include "pluginterfaces/vst/ivstprocesscontext.h"

#include <cmath>
#include <complex>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <unistd.h>

#include <chrono>
#include <thread>
#include <vector>
#include <execinfo.h>
#include <csignal>

static void segv_handler(int, siginfo_t* si, void*)
{
	void* bt[64];
	int n = backtrace(bt, 64);
	std::fprintf(stderr, "[vst3check] SEGV at %p\n", si ? si->si_addr : nullptr);
	backtrace_symbols_fd(bt, n, 2);
	_exit(139);
}
static struct SegvInit
{
	SegvInit()
	{
		struct sigaction sa{};
		sa.sa_sigaction = segv_handler;
		sa.sa_flags = SA_SIGINFO;
		sigaction(SIGSEGV, &sa, nullptr);
		sigaction(SIGBUS, &sa, nullptr);
	}
} g_segv_init;

using namespace Steinberg;
using namespace Steinberg::Vst;

static double goertzel(const std::vector<float>& samples, double freq, double sr)
{
	const double w = 2.0 * M_PI * freq / sr;
	const double coeff = 2.0 * std::cos(w);
	double s0 = 0.0, s1 = 0.0, s2 = 0.0;
	for (float x : samples)
	{
		s0 = static_cast<double>(x) + coeff * s1 - s2;
		s2 = s1;
		s1 = s0;
	}
	const double n = static_cast<double>(samples.size());
	return std::sqrt((s1 * s1 + s2 * s2 - coeff * s1 * s2)) / n;
}

int main(int argc, char** argv)
{
	setvbuf(stdout, nullptr, _IONBF, 0);
	if (argc < 2)
	{
		std::fprintf(stderr, "usage: %s <path JamJar.vst3 binary>\n", argv[0]);
		return 2;
	}
	void* mod = dlopen(argv[1], RTLD_NOW);
	if (!mod)
	{
		std::fprintf(stderr, "dlopen: %s\n", dlerror());
		return 1;
	}
	auto getFactory = reinterpret_cast<GetFactoryProc>(dlsym(mod, "GetPluginFactory"));
	if (!getFactory)
	{
		std::fprintf(stderr, "no GetPluginFactory export: %s\n", dlerror());
		return 1;
	}
	IPluginFactory* factory = getFactory();
	if (!factory)
	{
		std::fprintf(stderr, "GetPluginFactory returned null\n");
		return 1;
	}
	PFactoryInfo fi;
	factory->getFactoryInfo(&fi);
	std::printf("[vst3check] factory vendor=%s, classes=%d\n", fi.vendor,
	            factory->countClasses());

	// find the audio-effect class
	TUID procUid{};
	bool found = false;
	for (int32 i = 0; i < factory->countClasses(); i++)
	{
		PClassInfo ci;
		if (factory->getClassInfo(i, &ci) == kResultTrue &&
		    std::strcmp(ci.category, kVstAudioEffectClass) == 0)
		{
			std::memcpy(procUid, ci.cid, sizeof(TUID));
			std::printf("[vst3check] effect class: %s\n", ci.name);
			found = true;
			break;
		}
	}
	if (!found)
	{
		std::fprintf(stderr, "no kVstAudioEffectClass in factory\n");
		return 1;
	}

	IPluginBase* base = nullptr;
	if (factory->createInstance(procUid, IPluginBase::iid, reinterpret_cast<void**>(&base)) !=
	        kResultTrue ||
	    !base)
	{
		std::fprintf(stderr, "createInstance failed\n");
		return 1;
	}
	IComponent* comp = nullptr;
	base->queryInterface(IComponent::iid, reinterpret_cast<void**>(&comp));
	if (!comp)
	{
		std::fprintf(stderr, "not an IComponent\n");
		return 1;
	}
	if (comp->initialize(nullptr) != kResultOk)
	{
		std::fprintf(stderr, "initialize failed\n");
		return 1;
	}
	std::printf("[vst3check] buses: in=%d out=%d\n", comp->getBusCount(kAudio, kInput),
	            comp->getBusCount(kAudio, kOutput));

	SpeakerArrangement arr = SpeakerArr::kStereo;
	SpeakerArrangement ins[1] = {arr};
	SpeakerArrangement outs[1] = {arr};
	IAudioProcessor* audioProc = nullptr;
	base->queryInterface(IAudioProcessor::iid, reinterpret_cast<void**>(&audioProc));
	if (!audioProc)
	{
		std::fprintf(stderr, "not an IAudioProcessor\n");
		return 1;
	}
	audioProc->setBusArrangements(ins, 1, outs, 1);

	ProcessSetup setup{};
	setup.processMode = kRealtime;
	setup.symbolicSampleSize = kSample32;
	setup.sampleRate = 48000.0;
	setup.maxSamplesPerBlock = 512;
	if (audioProc->setupProcessing(setup) != kResultOk)
	{
		std::fprintf(stderr, "setupProcessing failed\n");
		return 1;
	}
	comp->setActive(true);

	const int32 n = 512;
	const double sr = 48000.0;
	std::vector<float> inL(n, 0.0f), inR(n, 0.0f);
	std::vector<float> outL(n), outR(n);
	float* inChans[2] = {inL.data(), inR.data()};
	float* outChans[2] = {outL.data(), outR.data()};
	AudioBusBuffers inBuf;
	inBuf.numChannels = 2;
	inBuf.channelBuffers32 = inChans;
	AudioBusBuffers outBuf;
	outBuf.numChannels = 2;
	outBuf.channelBuffers32 = outChans;

	std::vector<float> heard; // mono accumulation of rendered output
	ProcessContext pc{};
	pc.sampleRate = sr;
	pc.tempo = 120.0;
	double beats = 0.0;

	const double seconds = argc > 2 ? std::atof(argv[2]) : 12.0;
	const int blocks = static_cast<int>(seconds * sr / n);
	std::printf("[vst3check] processing %d blocks (%.0f s) at %d Hz\n", blocks, seconds,
	            static_cast<int>(sr));
	auto t0 = std::chrono::steady_clock::now();
	for (int b = 0; b < blocks; b++)
	{
		// wall-clock pacing: the hub grid runs in real time
		std::this_thread::sleep_until(t0 + std::chrono::microseconds(
		                                    static_cast<long>(b * (n / sr) * 1e6)));
		for (int32 i = 0; i < n; i++)
		{
			double t = (b * static_cast<double>(n) + i) / sr;
			inL[i] = 0.4f * static_cast<float>(std::sin(2.0 * M_PI * 880.0 * t));
			inR[i] = inL[i];
		}
		pc.state = ProcessContext::kPlaying | ProcessContext::kTempoValid |
		           ProcessContext::kProjectTimeMusicValid | ProcessContext::kBarPositionValid;
		pc.projectTimeMusic = beats;
		pc.barPositionMusic = std::floor(beats / 4.0) * 4.0;
		pc.projectTimeSamples = static_cast<TSamples>(b) * n;
		beats += (n / sr) * (120.0 / 60.0);

		ProcessData data{};
		data.numSamples = n;
		data.numInputs = 1;
		data.numOutputs = 1;
		data.inputs = &inBuf;
		data.outputs = &outBuf;
		data.processContext = &pc;
		if ((b % 200) == 0)
			std::printf("[vst3check] block %d/%d\n", b, blocks);
		if (audioProc->process(data) != kResultOk)
		{
			std::fprintf(stderr, "process() failed at block %d\n", b);
			return 1;
		}
		for (int32 i = 0; i < n; i++)
			heard.push_back(0.5f * (outL[i] + outR[i]));
	}
	std::this_thread::sleep_until(t0 + std::chrono::microseconds(
	                                    static_cast<long>(blocks * (n / sr) * 1e6) + 200000));

	comp->setActive(false);
	comp->terminate();
	comp->release();
	dlclose(mod);

	// ---- analysis (clapcheck-style) ----
	std::vector<float> tail(heard.begin() + heard.size() / 2, heard.end());
	const double tones[] = {440.0, 330.0, 220.0};
	double others = 0.0, floor_ = 0.0;
	for (double f : tones)
		others = std::max(others, goertzel(tail, f, sr));
	floor_ = goertzel(tail, 997.0, sr); // unoccupied bin = noise floor
	double click = goertzel(tail, 1500.0, sr);
	double clickOff = goertzel(tail, 1200.0, sr);
	double rms = 0.0;
	for (float x : tail)
		rms += static_cast<double>(x) * x;
	rms = std::sqrt(rms / tail.size());

	std::printf("[vst3check] others(440/330/220)=%.5f floor=%.5f click1500=%.5f click_off=%.5f rms=%.5f\n",
	            others, floor_, click, clickOff, rms);
	int fail = 0;
	if (others < 0.02)
	{
		std::fprintf(stderr, "[vst3check] FAIL: no 'others' audio (hub+sim live? joined?)\n");
		fail = 1;
	}
	if (click < 0.001 || click < clickOff * 2.0)
	{
		std::fprintf(stderr, "[vst3check] FAIL: click not audible at bar lines\n");
		fail = 1;
	}
	if (!fail)
		std::printf("[vst3check] PASS\n");
	return fail;
}
