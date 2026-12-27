//------------------------------------------------------------------------
// jamjar — VST3 shell
//
// A deliberately thin C++ wrapper: buses + params + factory in VST3, ALL
// audio/timing/network logic delegated over a small C ABI to the Rust core
// (crates/vst3core), which reuses the exact same clap-free `Session` the CLAP
// and AU wrappers run. VST3 hosts therefore inherit every timing fix.
//
// Config arrives the same way everywhere else: env vars or
// ~/.jamjar/config.env (written by the join handler) — JAMJAR_URL,
// JAMJAR_TOKEN, JAMJAR_NAME.
//------------------------------------------------------------------------

#include "jamjar_ids.h"

#include "public.sdk/source/vst/vstaudioeffect.h"
#include "public.sdk/source/vst/vsteditcontroller.h"
#include "pluginterfaces/vst/ivstprocesscontext.h"
#include "pluginterfaces/vst/ivstparameterchanges.h"
#include "public.sdk/source/main/pluginfactory_constexpr.h"

#include <cstring>
#include <vector>

//------------------------------------------------------------------------
// C ABI from crates/vst3core (jamjar-vst3core)
extern "C" {
int jamjar_abi_version(void);
void* jamjar_new(void);
void jamjar_free(void* h);
void jamjar_process(void* h, const float* in, float* out, long long frames);
void jamjar_set_host_sr(void* h, double sr);
void jamjar_set_transport(void* h, double beats, double bar, double tempo, int playing);
void jamjar_set_level(void* h, unsigned int pid, double v);
double jamjar_level(void* h, unsigned int pid);
}

namespace jamjar {

using namespace Steinberg;
using namespace Steinberg::Vst;

//------------------------------------------------------------------------
// Processor
//------------------------------------------------------------------------
class JamJarProcessor : public AudioEffect
{
public:
	JamJarProcessor() = default;
	~JamJarProcessor() noexcept override { releaseCore(); }

	tresult PLUGIN_API initialize(FUnknown* context) SMTG_OVERRIDE
	{
		tresult res = AudioEffect::initialize(context);
		if (res != kResultOk)
			return res;
		addAudioInput(STR16("Audio In"), SpeakerArr::kStereo);
		addAudioOutput(STR16("Audio Out"), SpeakerArr::kStereo);
		// hosts (and the validator) find our parameter provider through this
		setControllerClass(FUID::fromTUID(kControllerUID));
		return kResultOk;
	}

	// mono and stereo both fine: the core works in mono anyway.
	tresult PLUGIN_API setBusArrangements(SpeakerArrangement* inputs, int32 numIns,
	                                      SpeakerArrangement* outputs, int32 numOuts) SMTG_OVERRIDE
	{
		if (numIns == 1 && numOuts == 1 && inputs[0] == outputs[0] &&
		    (inputs[0] == SpeakerArr::kMono || inputs[0] == SpeakerArr::kStereo))
			return AudioEffect::setBusArrangements(inputs, numIns, outputs, numOuts);
		return kResultFalse;
	}

	tresult PLUGIN_API setupProcessing(ProcessSetup& setup) SMTG_OVERRIDE
	{
		tresult res = AudioEffect::setupProcessing(setup);
		if (res != kResultOk)
			return res;
		if (!mCore)
		{
			if (jamjar_abi_version() != 1)
				return kInternalError;
			mCore = jamjar_new();
			if (!mCore)
				return kInternalError;
		}
		jamjar_set_host_sr(mCore, setup.sampleRate);
		return kResultOk;
	}

	tresult PLUGIN_API process(ProcessData& data) SMTG_OVERRIDE
	{
		if (!mCore)
			return kResultFalse;

		// parameter changes (Click / Others level)
		if (data.inputParameterChanges)
		{
			int32 numParams = data.inputParameterChanges->getParameterCount();
			for (int32 i = 0; i < numParams; i++)
			{
				if (IParamValueQueue* q = data.inputParameterChanges->getParameterData(i))
				{
					ParamValue value = 0.0;
					int32 sampleOffset = 0;
					if (q->getPointCount() > 0 &&
					    q->getPoint(q->getPointCount() - 1, sampleOffset, value) == kResultTrue)
						jamjar_set_level(mCore, q->getParameterId(), value);
				}
			}
		}

		// transport snapshot — same snapshot-first lesson as the CLAP wrapper:
		// hosts deliver timing per block, not only as queued events.
		if (ProcessContext* pc = data.processContext)
		{
			double beats = -1.0, bar = -1.0, tempo = -1.0;
			if (pc->state & ProcessContext::kProjectTimeMusicValid)
				beats = pc->projectTimeMusic;
			if (pc->state & ProcessContext::kBarPositionValid)
				bar = pc->barPositionMusic;
			if (pc->state & ProcessContext::kTempoValid)
				tempo = pc->tempo;
			jamjar_set_transport(mCore, beats, bar, tempo,
			                     (pc->state & ProcessContext::kPlaying) ? 1 : 0);
		}

		const int32 n = data.numSamples;
		if (n <= 0)
			return kResultOk;

		mIn.assign(static_cast<size_t>(n), 0.0f);
		mOut.assign(static_cast<size_t>(n), 0.0f);

		// mono-mix every active input channel of bus 0 (CLAP wrapper parity)
		AudioBusBuffers& in = data.inputs[0];
		if (in.numChannels > 0 && in.channelBuffers32)
		{
			for (int32 c = 0; c < in.numChannels; c++)
			{
				const float* buf = in.channelBuffers32[c];
				if (!buf)
					continue;
				for (int32 i = 0; i < n; i++)
					mIn[static_cast<size_t>(i)] += buf[i];
			}
		}

		jamjar_process(mCore, mIn.data(), mOut.data(), static_cast<long long>(n));

		AudioBusBuffers& out = data.outputs[0];
		if (out.numChannels > 0 && out.channelBuffers32)
		{
			for (int32 c = 0; c < out.numChannels; c++)
			{
				if (float* buf = out.channelBuffers32[c])
					std::memcpy(buf, mOut.data(), static_cast<size_t>(n) * sizeof(float));
			}
		}
		return kResultOk;
	}

	static FUnknown* createInstance(void* /*context*/) { return static_cast<IAudioProcessor*>(new JamJarProcessor()); }

private:
	void releaseCore()
	{
		if (mCore)
		{
			jamjar_free(mCore);
			mCore = nullptr;
		}
	}

	void* mCore = nullptr;
	std::vector<float> mIn, mOut;
};

//------------------------------------------------------------------------
// Controller (no GUI; the two level params just need to exist so hosts can
// list + automate them)
//------------------------------------------------------------------------
class JamJarController : public EditController
{
public:
	tresult PLUGIN_API initialize(FUnknown* context) SMTG_OVERRIDE
	{
		tresult res = EditController::initialize(context);
		if (res != kResultOk)
			return res;
		parameters.addParameter(STR16("Click Level"), STR16("%"), 0, 1.0,
		                        ParameterInfo::kCanAutomate, kClickLevelId);
		parameters.addParameter(STR16("Others Level"), STR16("%"), 0, 1.0,
		                        ParameterInfo::kCanAutomate, kOthersLevelId);
		return kResultOk;
	}

	static FUnknown* createInstance(void* /*context*/) { return static_cast<IEditController*>(new JamJarController()); }
};

} // namespace jamjar

//------------------------------------------------------------------------
// Factory — kept at global scope so the extern "C" GetPluginFactory from
// pluginterfaces/base/ipluginbase.h matches the macro's definition exactly.
//------------------------------------------------------------------------
BEGIN_FACTORY_DEF("jamjar", "https://github.com/spidertje/jamjar", "hello@jamjar.local", 2)

DEF_CLASS(jamjar::kProcessorUID, Steinberg::PClassInfo::kManyInstances,
          kVstAudioEffectClass, "jamjar",
          Steinberg::Vst::kDistributable, "Fx|Networking|Jam", "0.1.0",
          kVstVersionString, jamjar::JamJarProcessor::createInstance, nullptr)

DEF_CLASS(jamjar::kControllerUID, Steinberg::PClassInfo::kManyInstances,
          kVstComponentControllerClass, "jamjar Controller", 0, "", "0.1.0",
          kVstVersionString, jamjar::JamJarController::createInstance, nullptr)

END_FACTORY
