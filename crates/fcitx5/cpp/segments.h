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
    // The candidate page, set on every UI update. The candidate list the
    // UI addon sees holds only the current page, so the page indicator
    // and the page progress bar need these to know where the page sits.
    bool has_page_info = false;
    // Absolute index of the first candidate on the page.
    int page_start = 0;
    // Candidates per page, as the engine cut the shown page. The page
    // indicator derives page numbers from this, never from a config
    // re-read, which can disagree mid-edit.
    int page_size = 0;
    // Candidates in total, across all pages.
    int total = 0;
    // Predictions (no number labels). The `current` footer style shows
    // the Tab hint for these; `page` / `count` still show numbers.
    bool suggestion = false;
};

} // namespace sweetime
