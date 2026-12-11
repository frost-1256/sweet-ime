// The conversion's segments, passed from the engine addon (sweetime) to the
// candidate window addon (sweetui) through an input context property.
//
// fcitx5 normalizes the client preedit, merging adjacent runs with the same
// format, so the UI addon cannot recover every segment boundary from it.

#pragma once

#include <fcitx/inputcontextproperty.h>

#include <string>
#include <vector>

namespace sweetime {

inline constexpr const char *kSegmentsProperty = "sweetimeSegments";

struct Segment {
    std::string text;
    bool focused = false;
};

class SegmentsProperty : public fcitx::InputContextProperty {
public:
    // The preedit as the engine split it, set on every UI update.
    std::vector<Segment> segments;
};

} // namespace sweetime
