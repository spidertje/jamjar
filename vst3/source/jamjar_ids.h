//------------------------------------------------------------------------
// jamjar VST3 — unique class ids (stable: hosts cache these per project)
//------------------------------------------------------------------------
#pragma once

#include "pluginterfaces/base/funknown.h"
#include "pluginterfaces/vst/vsttypes.h"

namespace jamjar {

//------------------------------------------------------------------------
static DECLARE_UID (kProcessorUID, 0x4A6A2025, 0x56534333, 0x9A7204A4, 0x9414A001);
static DECLARE_UID (kControllerUID, 0x4A6A2025, 0x56534333, 0x9A7204A4, 0x9414A002);

//------------------------------------------------------------------------
// must match crates/vst3core (JJ_PID_*)
enum ParamIDs : Steinberg::Vst::ParamID
{
	kBypassId = 0,
	kClickLevelId = 1,
	kOthersLevelId = 2
};

} // namespace jamjar
